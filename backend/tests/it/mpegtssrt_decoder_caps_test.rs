//! The video decoder in an MPEG-TS/SRT Input sees what its consumer accepts
//! (#1888).
//!
//! `decodebin` plugs the decoder, which picks its output memory before its pad
//! is added. Until then the block answers the decoder's caps query from behind
//! its `video_output`. The sign of that here is a CAPS query arriving there
//! while `decodebin` has no source pad yet: nothing else asks then, since
//! nothing is linked into that pad.
//!
//! CI has no VA-API, so this does not show DMABuf being negotiated. It shows
//! that the query is forwarded, and that software decoding into a GL consumer
//! still delivers frames with it.

use crate::common;

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use strom_types::{BlockInstance, Flow, PropertyValue as PV};

/// Elements the flows use beyond core GStreamer and GL.
const REQUIRED: &[&str] = &[
    "videotestsrc",
    "capsfilter",
    "x264enc",
    "h264parse",
    "mpegtsmux",
    "srtsink",
    "srtsrc",
    "decodebin",
    "tsdemux",
    "avdec_h264",
    "fakesink",
];

fn elem(id: &str, ty: &str, props: Vec<(&str, PV)>) -> strom_types::Element {
    strom_types::Element {
        id: id.to_string(),
        element_type: ty.to_string(),
        properties: props.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    }
}

fn link(flow: &mut Flow, from: &str, to: &str) {
    flow.links.push(strom_types::Link {
        from: from.to_string(),
        to: to.to_string(),
    });
}

fn block(id: &str, definition: &str, properties: HashMap<String, PV>) -> BlockInstance {
    let computed_external_pads = strom::blocks::builtin::get_builder(definition)
        .and_then(|builder| builder.get_external_pads(&properties));
    BlockInstance {
        id: id.to_string(),
        block_definition_id: definition.to_string(),
        name: None,
        properties,
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads,
    }
}

fn srt_block(id: &str, definition: &str, port: u16, mode: &str) -> BlockInstance {
    block(
        id,
        definition,
        HashMap::from([
            ("num_video_tracks".to_string(), PV::UInt(1)),
            ("num_audio_tracks".to_string(), PV::UInt(0)),
            (
                "srt_uri".to_string(),
                PV::String(format!("srt://127.0.0.1:{port}?mode={mode}")),
            ),
        ]),
    )
}

fn sender_flow(port: u16) -> Flow {
    let mut flow = Flow::new("caps_sender".to_string());
    let mut output = srt_block("tsout", "builtin.mpegtssrt_output", port, "listener");
    output
        .properties
        .insert("wait_for_connection".to_string(), PV::Bool(false));
    flow.blocks.push(output);
    flow.elements
        .push(elem("src", "videotestsrc", vec![("is-live", PV::Bool(true))]));
    flow.elements.push(elem(
        "caps",
        "capsfilter",
        vec![(
            "caps",
            PV::String("video/x-raw,format=I420,width=320,height=240,framerate=25/1".to_string()),
        )],
    ));
    flow.elements
        .push(elem("enc", "x264enc", vec![("key-int-max", PV::UInt(25))]));
    link(&mut flow, "src:src", "caps:sink");
    link(&mut flow, "caps:src", "enc:sink");
    link(&mut flow, "enc:src", "tsout:video_in");
    flow
}

/// An MPEG-TS/SRT Input (decode on) into a GL consumer.
fn receiver_flow(port: u16) -> Flow {
    let mut flow = Flow::new("caps_receiver".to_string());
    flow.blocks.push(srt_block(
        "tsin",
        "builtin.mpegtssrt_input",
        port,
        "caller",
    ));
    flow.elements.push(elem("upload", "glupload", vec![]));
    flow.elements.push(elem(
        "sink",
        "fakesink",
        vec![("sync", PV::Bool(false)), ("async", PV::Bool(false))],
    ));
    link(&mut flow, "tsin:video_out", "upload:sink");
    link(&mut flow, "upload:src", "sink:sink");
    flow
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
#[serial_test::serial(srt)]
async fn the_decoder_asks_the_consumer_before_its_pad_is_added() {
    if !common::gl_available(&["glupload"]) || !common::plugins_available(REQUIRED) {
        return;
    }
    let port = common::listener_port();
    let mut sender = common::manager::build(&sender_flow(port)).expect("sender builds");
    let mut receiver = common::manager::build(&receiver_flow(port)).expect("receiver builds");

    let by_name = |name: &str| {
        receiver
            .pipeline()
            .by_name(name)
            .unwrap_or_else(|| panic!("no element {name}"))
    };

    let early_queries = Arc::new(AtomicU64::new(0));
    let count = early_queries.clone();
    let decodebin = by_name("tsin:decodebin").downgrade();
    by_name("tsin:video_output")
        .static_pad("sink")
        .expect("identity sink pad")
        .add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, move |_, info| {
            if let Some(gst::PadProbeData::Query(query)) = &info.data {
                let unexposed = decodebin
                    .upgrade()
                    .is_some_and(|d| d.src_pads().is_empty());
                if query.type_() == gst::QueryType::Caps && unexposed {
                    count.fetch_add(1, Ordering::Relaxed);
                }
            }
            gst::PadProbeReturn::Ok
        });

    let frames = Arc::new(AtomicU64::new(0));
    let count = frames.clone();
    // Counts buffers into the test's own sink only.
    by_name("sink")
        .static_pad("sink")
        .expect("fakesink sink pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            count.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });

    sender.start().expect("sender starts");
    receiver.start().expect("receiver starts");

    let deadline = Instant::now() + Duration::from_secs(20);
    while frames.load(Ordering::Relaxed) < 10 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let delivered = frames.load(Ordering::Relaxed);
    let sender_error = common::bus::first_error(&sender.pipeline().bus().unwrap(), Duration::ZERO);
    let receiver_error =
        common::bus::first_error(&receiver.pipeline().bus().unwrap(), Duration::ZERO);
    let _ = receiver.stop();
    let _ = sender.stop();

    assert!(
        delivered >= 10,
        "the GL consumer must get frames, got {delivered} (sender error: {sender_error:?}, \
         receiver error: {receiver_error:?})"
    );
    assert!(
        early_queries.load(Ordering::Relaxed) > 0,
        "no caps query reached the block's video output while decodebin had no source pad: \
         the decoder cannot have seen what the consumer accepts"
    );
}
