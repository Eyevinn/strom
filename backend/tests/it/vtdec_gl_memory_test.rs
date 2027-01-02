//! Diagnostic for #1750: what `vtdec_hw` in the Media Player's decode pipeline
//! hands to the flow on macOS.
//!
//! On macOS the flow's first `glcolorconvert` fails on the player's frames with
//! "input must be GstGLMemory" although the caps say GL memory. The flow is
//! Media Player (`decode`, otherwise defaults), Video Format at its defaults
//! and a `fakesink`, playing the H.264 file with B-frames that
//! `tams_import_gap_test` generates. It is run twice:
//!
//! - with test-only probes that take the first video buffer at the decoder's
//!   source pad and at the player's `appsrc`: its memories, their allocators,
//!   whether they are `GstGLMemory`, and whether their GL context is the one of
//!   the flow's converter;
//! - with no probe on the player, to say whether a user's flow gets the error.
//!
//! Both print what they find and do not fail on the error itself: this is not
//! a regression test. They run where `vtdec_hw` exists (macOS) and say so
//! where they skip.

#![cfg(not(target_os = "windows"))]

use crate::common;
use crate::common::bounded::run_async_within;
use crate::common::media_player::run_glib_main_loop;
use crate::tams_import_gap_test::{block, write_source, REQUIRED};

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer_gl as gst_gl;
use gstreamer_gl::prelude::GLContextExt;
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use strom::blocks::builtin::mediaplayer::{MediaPlayerKey, MEDIA_PLAYER_REGISTRY};
use strom_types::{Element, Flow, Link, PropertyValue, StromEvent};
use tokio::sync::broadcast::error::TryRecvError;

const GL_REQUIRED: &[&str] = &[
    "gltestsrc",
    "glupload",
    "glcolorconvert",
    "glcolorscale",
    "gldownload",
];
/// The converter that posted the error in the reports on #1750.
const FAILING_CONVERTER: &str = "format:input_1_glcolorconvert";
/// Frames at the flow's sink after which a run with no error is over: 1 s.
const FRAMES_ENOUGH: u64 = 50;
const DEADLINE: Duration = Duration::from_secs(20);
const SCENARIO: Duration = Duration::from_secs(90);

fn report(line: String) {
    // Not `println!`: libtest captures that for a passing test (#1528).
    let _ = writeln!(std::io::stderr(), "vtdec_gl_memory: {line}");
}

/// One memory of a buffer.
struct MemoryFacts {
    allocator: String,
    size: usize,
    is_gl_memory: bool,
    is_gl_base_memory: bool,
    /// The GL context of a `GstGLBaseMemory`.
    context: Option<glib::WeakRef<gst_gl::GLContext>>,
}

impl MemoryFacts {
    fn of(memory: &gst::MemoryRef) -> Self {
        let allocator = memory.allocator().map_or_else(
            || "none".to_string(),
            |a| {
                format!(
                    "{} (GType {}, memory type {})",
                    a.name(),
                    a.type_().name(),
                    a.memory_type()
                )
            },
        );
        let base = memory.downcast_memory_ref::<gst_gl::GLBaseMemory>();
        Self {
            allocator,
            size: memory.size(),
            is_gl_memory: memory.downcast_memory_ref::<gst_gl::GLMemory>().is_some(),
            is_gl_base_memory: base.is_some(),
            context: base.map(|m| m.context().downgrade()),
        }
    }
}

/// The first buffer seen on a pad.
struct FirstBuffer {
    point: String,
    caps: String,
    memories: Vec<MemoryFacts>,
}

/// Keep the first buffer that leaves `pad` in `seen`. A test-only probe that
/// removes itself after that buffer.
fn watch_first_buffer(pad: &gst::Pad, point: String, seen: &Arc<OnceLock<FirstBuffer>>) {
    let seen = Arc::clone(seen);
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let Some(buffer) = info.buffer() else {
            return gst::PadProbeReturn::Ok;
        };
        let caps = pad
            .current_caps()
            .map_or_else(|| "none".to_string(), |c| c.to_string());
        let memories = (0..buffer.n_memory())
            .map(|i| MemoryFacts::of(buffer.peek_memory(i)))
            .collect();
        let _ = seen.set(FirstBuffer {
            point: point.clone(),
            caps,
            memories,
        });
        gst::PadProbeReturn::Remove
    });
}

/// The GL context of an element that has one.
fn element_context(element: &gst::Element) -> Option<gst_gl::GLContext> {
    element
        .find_property("context")
        .filter(|p| p.flags().contains(glib::ParamFlags::READABLE))?;
    element
        .property_value("context")
        .get::<Option<gst_gl::GLContext>>()
        .ok()
        .flatten()
}

fn factory_name(element: &gst::Element) -> String {
    element
        .factory()
        .map_or_else(|| "-".to_string(), |f| f.name().to_string())
}

/// Print `first`, and compare the GL context of each of its memories with the
/// flow's converter's.
fn report_buffer(first: &FirstBuffer, flow_context: Option<&gst_gl::GLContext>) {
    let point = &first.point;
    report(format!("{point}: caps {}", first.caps));
    report(format!("{point}: {} memories", first.memories.len()));
    for (i, memory) in first.memories.iter().enumerate() {
        report(format!(
            "{point}: memory {i}: allocator {}, {} bytes, GLMemory {}, GLBaseMemory {}",
            memory.allocator, memory.size, memory.is_gl_memory, memory.is_gl_base_memory
        ));
        let Some(weak) = &memory.context else {
            report(format!(
                "{point}: memory {i}: no GL context to compare, it is not a GstGLBaseMemory"
            ));
            continue;
        };
        let (Some(context), Some(flow_context)) = (weak.upgrade(), flow_context) else {
            report(format!(
                "{point}: memory {i}: cannot compare contexts: memory's alive {}, \
                 {FAILING_CONVERTER} has one {}",
                weak.upgrade().is_some(),
                flow_context.is_some()
            ));
            continue;
        };
        report(format!(
            "{point}: memory {i}: GL context {}, {FAILING_CONVERTER} has {}: same {}, \
             can share {}",
            context.name(),
            flow_context.name(),
            context == *flow_context,
            context.can_share(flow_context)
        ));
    }
}

/// Media Player (`decode`, otherwise defaults) → Video Format → `fakesink`.
fn player_flow(name: &str) -> Flow {
    let mut flow = Flow::new(name);
    for (id, y) in [("sink", 100.0), ("asink", 300.0)] {
        flow.elements.push(Element {
            id: id.to_string(),
            element_type: "fakesink".to_string(),
            properties: HashMap::from([("async".to_string(), PropertyValue::Bool(false))]),
            position: [300.0, y].into(),
            pad_properties: HashMap::new(),
        });
    }
    flow.blocks = vec![
        block(
            "player",
            "builtin.media_player",
            vec![("decode", PropertyValue::Bool(true))],
        ),
        block("format", "builtin.videoformat", vec![]),
    ];
    flow.links = [
        ("player:video_out", "format:video_in"),
        ("format:video_out", "sink:sink"),
        ("player:audio_out", "asink:sink"),
    ]
    .into_iter()
    .map(|(from, to)| Link {
        from: from.to_string(),
        to: to.to_string(),
    })
    .collect();
    flow
}

/// Play a generated H.264 file through [`player_flow`] and print whether the
/// flow posts an error. With `probe`, print what the first video buffer is.
async fn play(probe: bool) {
    let case = if probe { "probed" } else { "unprobed" };
    report(format!("{case}: {}", gst::version_string()));
    let dir = tempfile::tempdir().expect("media dir");
    let source = dir.path().join("source.ts");
    write_source(&source, &[], false);

    run_glib_main_loop();
    let state = common::state::with_media(dir.path());
    let mut events = state.events().subscribe();
    let flow = player_flow("vtdec_gl_memory");
    let flow_id = flow.id;
    tokio::time::timeout(DEADLINE, state.upsert_flow(flow))
        .await
        .expect("upsert_flow did not answer")
        .expect("upsert_flow failed");
    tokio::time::timeout(DEADLINE, state.start_flow(&flow_id))
        .await
        .expect("start_flow did not answer")
        .expect("start_flow failed");
    // Until the flow plays, the player has no clock.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let player = MEDIA_PLAYER_REGISTRY
        .get(&MediaPlayerKey {
            flow_id,
            block_id: "player".to_string(),
        })
        .expect("the Media Player registered");
    let internal = player
        .internal_pipeline
        .read()
        .unwrap()
        .clone()
        .expect("the decode pipeline");
    let pipeline = player.video_appsrcs[0]
        .parent()
        .and_downcast::<gst::Pipeline>()
        .expect("the flow's pipeline");

    let frames = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&frames);
    pipeline
        .by_name("sink")
        .expect("the video fakesink")
        .static_pad("sink")
        .expect("its sink pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });

    let at_decoder: Arc<OnceLock<FirstBuffer>> = Arc::default();
    let at_appsrc: Arc<OnceLock<FirstBuffer>> = Arc::default();
    let added = probe.then(|| {
        watch_first_buffer(
            &player.video_appsrcs[0]
                .static_pad("src")
                .expect("the appsrc's src pad"),
            "player:appsrc_video".to_string(),
            &at_appsrc,
        );
        // The decoder does not exist until the file is loaded.
        let seen = Arc::clone(&at_decoder);
        internal.connect_deep_element_added(move |_, _, element| {
            let factory = factory_name(element);
            if !factory.starts_with("vtdec") {
                return;
            }
            if let Some(pad) = element.static_pad("src") {
                watch_first_buffer(&pad, format!("{factory} src pad"), &seen);
            }
        })
    });

    let uri = glib::filename_to_uri(&source, None)
        .expect("a file URI")
        .to_string();
    player.set_playlist(vec![uri]);
    player.goto(0).expect("goto failed");

    let mut error = None;
    let started = Instant::now();
    while error.is_none() && frames.load(Ordering::Relaxed) < FRAMES_ENOUGH {
        if started.elapsed() > DEADLINE {
            break;
        }
        match events.try_recv() {
            Ok(StromEvent::PipelineError {
                flow_id: f,
                error: text,
                source,
            }) if f == flow_id => error = Some((text, source)),
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty) => tokio::time::sleep(Duration::from_millis(20)).await,
            Err(TryRecvError::Closed) => panic!("{case}: event channel closed"),
        }
    }
    // An error can follow the last frame counted.
    tokio::time::sleep(Duration::from_millis(500)).await;
    while error.is_none() {
        match events.try_recv() {
            Ok(StromEvent::PipelineError {
                flow_id: f,
                error: text,
                source,
            }) if f == flow_id => error = Some((text, source)),
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(_) => break,
        }
    }

    let converted = frames.load(Ordering::Relaxed);
    match &error {
        Some((text, source)) => report(format!(
            "{case}: PipelineError posted by {}: {text} ({converted} frames at the sink)",
            source.as_deref().unwrap_or("an unnamed element")
        )),
        None => report(format!(
            "{case}: no PipelineError, {converted} frames at the sink"
        )),
    }
    report(format!(
        "{case}: `Failed to convert video buffer` posted: {}",
        error
            .as_ref()
            .is_some_and(|(text, _)| text.contains("Failed to convert video buffer"))
    ));

    if let Some(handler) = added {
        internal.disconnect(handler);
        let decoders: Vec<String> = internal
            .iterate_recurse()
            .into_iter()
            .flatten()
            .map(|e| format!("{} [{}]", e.name(), factory_name(&e)))
            .collect();
        report(format!("{case}: decode pipeline: {}", decoders.join(", ")));

        let mut flow_context = None;
        for element in pipeline.iterate_recurse().into_iter().flatten() {
            let Some(context) = element_context(&element) else {
                continue;
            };
            report(format!(
                "{case}: flow element {} [{}] has GL context {}",
                element.name(),
                factory_name(&element),
                context.name()
            ));
            if element.name() == FAILING_CONVERTER {
                flow_context = Some(context);
            }
        }
        for (point, seen) in [
            ("vtdec src pad", &at_decoder),
            ("player:appsrc_video", &at_appsrc),
        ] {
            match seen.get() {
                Some(first) => report_buffer(first, flow_context.as_ref()),
                None => report(format!("{case}: {point}: no buffer seen")),
            }
        }
    }

    tokio::time::timeout(DEADLINE, state.stop_flow(&flow_id))
        .await
        .expect("stop_flow did not answer")
        .expect("stop_flow failed");

    assert!(
        error.is_some() || converted > 0,
        "{case}: neither a frame nor an error in {DEADLINE:?}, nothing was measured"
    );
    if probe {
        assert!(
            at_appsrc.get().is_some(),
            "{case}: no video buffer left the player's appsrc, nothing was measured"
        );
    }
}

/// Whether this host can run [`play`]; says why when it cannot.
fn can_run() -> bool {
    gst::init().expect("GStreamer initialises");
    common::init_static_plugins();
    if gst::ElementFactory::find("vtdec_hw").is_none() {
        common::skip_notice(
            "SKIP: vtdec_gl_memory: no vtdec_hw element, the decoder this reports on \
             (macOS only, #1750)",
        );
        return false;
    }
    common::gl_available(GL_REQUIRED) && common::plugins_available(REQUIRED)
}

#[test]
#[serial_test::serial(gl)]
fn report_what_vtdec_hands_the_flow() {
    if !can_run() {
        return;
    }
    run_async_within(SCENARIO, || play(true));
}

#[test]
#[serial_test::serial(gl)]
fn report_whether_a_decoded_file_converts_in_video_format() {
    if !can_run() {
        return;
    }
    run_async_within(SCENARIO, || play(false));
}
