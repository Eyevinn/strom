//! The MPEG-TS/SRT Output keeps `srtsink`'s upstream QoS events at the sink
//! (#1876).
//!
//! The pads are activated and the events sent by hand: no element changes state,
//! so no SRT socket is opened.

use crate::common;

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use strom::blocks::builtin::mpegtssrt::MpegTsSrtOutputBuilder;
use strom::blocks::BlockBuilder;
use strom_types::PropertyValue;

/// Count the upstream events that reach `mpegtsmux` after one QoS event and one
/// other event leave `srtsink`'s sink pad, as `(qos, other)`.
fn events_at_muxer(mode: &str) -> (usize, usize) {
    let ctx = common::block::context();
    let properties = HashMap::from([(
        "srt_uri".to_string(),
        PropertyValue::String(format!("srt://127.0.0.1:9?mode={mode}")),
    )]);
    let built = MpegTsSrtOutputBuilder
        .build("srt_out", &properties, &ctx)
        .expect("MPEG-TS/SRT Output block builds");
    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);
    let mut active = Vec::new();
    let mut pad = |element: &str, name: &str| {
        let pad = by_id[&format!("srt_out:{element}")]
            .static_pad(name)
            .expect("block pad");
        pad.set_active(true).expect("activate pad");
        active.push(pad.clone());
        pad
    };
    // A caller has a queue between the muxer and the sink, a listener none.
    if by_id.contains_key("srt_out:srtsink_queue") {
        pad("srtsink_queue", "sink");
        pad("srtsink_queue", "src");
    }
    let mux_src = pad("mpegtsmux", "src");
    let sink = pad("srtsink", "sink");

    let qos = Arc::new(AtomicUsize::new(0));
    let other = Arc::new(AtomicUsize::new(0));
    let (seen_qos, seen_other) = (qos.clone(), other.clone());
    mux_src.add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
        if let Some(gst::PadProbeData::Event(ref event)) = info.data {
            match event.type_() {
                gst::EventType::Qos => {
                    seen_qos.fetch_add(1, Ordering::SeqCst);
                }
                gst::EventType::CustomUpstream => {
                    seen_other.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
        }
        gst::PadProbeReturn::Ok
    });

    sink.push_event(gst::event::Qos::new(
        gst::QOSType::Underflow,
        1.5,
        1_000_000,
        gst::ClockTime::ZERO,
    ));
    sink.push_event(gst::event::CustomUpstream::new(
        gst::Structure::builder("strom-test").build(),
    ));
    // Activating a src pad started its element's task; stop it.
    for pad in active {
        pad.set_active(false).expect("deactivate pad");
    }
    (qos.load(Ordering::SeqCst), other.load(Ordering::SeqCst))
}

#[test]
#[serial_test::serial(srt)]
fn srt_output_keeps_upstream_qos_events_at_the_sink() {
    gst::init().unwrap();
    if !common::plugins_available(&["mpegtsmux", "srtsink", "queue"]) {
        return;
    }
    for mode in ["caller", "listener"] {
        // The other event shows that the path to the muxer is open.
        assert_eq!(events_at_muxer(mode), (0, 1), "{mode}: (QoS, other)");
    }
}
