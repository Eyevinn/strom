//! An MPEG-TS/SRT sender and an MPEG-TS/SRT Input (decode on) into a GL
//! consumer, for the two tests of what the input's video decoder sees (#1888).

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use strom_types::{BlockInstance, Flow, PropertyValue as PV};

/// Elements the flows use beyond core GStreamer, GL and the video decoder.
pub const REQUIRED: &[&str] = &[
    "videotestsrc",
    "capsfilter",
    "x264enc",
    "h264parse",
    "mpegtsmux",
    "srtsink",
    "srtsrc",
    "decodebin",
    "tsdemux",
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
    flow.elements.push(elem(
        "src",
        "videotestsrc",
        vec![("is-live", PV::Bool(true))],
    ));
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
    flow.blocks
        .push(srt_block("tsin", "builtin.mpegtssrt_input", port, "caller"));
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

/// What the receiver's consumer got.
pub struct Delivery {
    pub frames: u64,
    pub sender_error: Option<String>,
    pub receiver_error: Option<String>,
}

/// Run both flows until the GL consumer has 10 frames, or for 20 seconds.
pub async fn run_into_gl() -> Delivery {
    let port = crate::common::listener_port();
    let mut sender = crate::common::manager::build(&sender_flow(port)).expect("sender builds");
    let mut receiver =
        crate::common::manager::build(&receiver_flow(port)).expect("receiver builds");

    let frames = Arc::new(AtomicU64::new(0));
    let count = frames.clone();
    // Counts buffers into the test's own sink only.
    receiver
        .pipeline()
        .by_name("sink")
        .expect("fakesink")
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
    let delivery = Delivery {
        frames: frames.load(Ordering::Relaxed),
        sender_error: crate::common::bus::first_error(
            &sender.pipeline().bus().unwrap(),
            Duration::ZERO,
        )
        .map(|e| format!("{e:?}")),
        receiver_error: crate::common::bus::first_error(
            &receiver.pipeline().bus().unwrap(),
            Duration::ZERO,
        )
        .map(|e| format!("{e:?}")),
    };
    let _ = receiver.stop();
    let _ = sender.stop();
    delivery
}
