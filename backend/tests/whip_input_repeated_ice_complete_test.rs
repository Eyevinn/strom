//! A publisher's ICE gathering that reports `complete` a second time must not
//! take Strom down.
//!
//! `whipserversrc`'s signaller (gst-plugin-webrtc 0.15, `whip_signaller`)
//! hands the SDP answer to the waiting POST on the first `complete` of a
//! session's webrtcbin and panics, inside a GObject callback that cannot
//! unwind, on any later one: the process aborts (#1289, the same `.expect` as
//! #1283 on the WHEP side).
//!
//! The test builds the real WHIP Input block and starts one session the way the
//! session manager does, POSTs one offer, and once the answer is back sends
//! `notify::ice-gathering-state` on the session's webrtcbin again, which is
//! what the signaller sees when gathering completes a second time. Without the
//! block's guard the process aborts there, which is why this file has a test
//! binary of its own (see `backend/Cargo.toml`). The signaller must then still
//! answer a request that takes its settings lock: the lock is not poisoned.

pub mod common;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use strom::blocks::builtin::whip::{create_whipserversrc_for_session, WHIPInputBuilder};
use strom::blocks::BlockBuilder;
use strom::whip_session_manager::WhipSessionManager;
use strom_types::PropertyValue;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_webrtc::WebRTCICEGatheringState;

/// `nicesrc` is in gstreamer1.0-nice and `whipserversrc` in gst-plugins-rs;
/// CI installs both.
const REQUIRED: &[&str] = &[
    "whipserversrc",
    "webrtcbin",
    "nicesrc",
    "dtlssrtpenc",
    "appsrc",
    "tee",
    "fakesink",
];

const INSTANCE: &str = "whip_in";

/// Skipping on a missing element passes green and guards nothing, so CI sets
/// `STROM_REQUIRE_GST_PLUGINS=1` to turn a skip into a failure.
fn plugins_available() -> bool {
    common::init_static_plugins();
    common::plugins_available(REQUIRED)
}

/// A video-only H.264 offer shaped like Chrome's publisher offer. The ICE and
/// DTLS values are syntactically valid and never used: the server gathers its
/// candidates and answers without reaching the publisher.
const OFFER: &str = "v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
a=extmap-allow-mixed\r\n\
a=msid-semantic: WMS stream0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 102\r\n\
c=IN IP4 0.0.0.0\r\n\
a=rtcp:9 IN IP4 0.0.0.0\r\n\
a=ice-ufrag:abcd\r\n\
a=ice-pwd:abcdefghijklmnopqrstuvwx\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 7B:8B:F0:65:5F:78:E2:51:3B:AC:6F:F3:3F:46:1B:35:DC:B8:5F:64:1A:24:C2:43:F0:A1:58:D0:A1:2C:19:08\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=msid:stream0 track0\r\n\
a=rtcp-mux\r\n\
a=rtcp-rsize\r\n\
a=rtpmap:102 H264/90000\r\n\
a=rtcp-fb:102 nack\r\n\
a=rtcp-fb:102 nack pli\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=ssrc:2002 cname:test\r\n\
a=ssrc:2002 msid:stream0 track0\r\n";

/// Send one HTTP request to the session's internal WHIP endpoint and return the
/// status line. An empty string means the server closed the connection without
/// an answer, which is what a panicked handler looks like. Retries the connect
/// until the signaller's HTTP server is listening.
fn request(port: u16, method: &str, body: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => panic!("WHIP endpoint on port {} never listened: {}", port, e),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("read timeout");
    let content_type = if body.is_empty() {
        String::new()
    } else {
        "Content-Type: application/sdp\r\n".to_string()
    };
    let request = format!(
        "{} /whip/endpoint HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{}Content-Length: {}\r\n\
         Connection: close\r\n\r\n{}",
        method,
        port,
        content_type,
        body.len(),
        body
    );
    stream.write_all(request.as_bytes()).expect("send request");
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response.lines().next().unwrap_or_default().to_string()
}

#[test]
fn second_ice_gathering_complete_does_not_abort() {
    gst::init().expect("gstreamer init");
    if !plugins_available() {
        return;
    }

    // The real block in a flow pipeline, its video output into a fakesink.
    let ctx = common::block::context();
    let built = WHIPInputBuilder
        .build(
            INSTANCE,
            &HashMap::from([
                (
                    "endpoint_id".to_string(),
                    PropertyValue::String("repeated-ice-complete-test".to_string()),
                ),
                (
                    "mode".to_string(),
                    PropertyValue::String("video".to_string()),
                ),
                ("max_sessions".to_string(), PropertyValue::Int(1)),
                ("decode".to_string(), PropertyValue::Bool(false)),
            ]),
            &ctx,
        )
        .expect("WHIP Input block builds");
    let flow = gst::Pipeline::new();
    let by_id = common::block::install(&flow, &built);
    let consumer = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .expect("fakesink");
    flow.add(&consumer).expect("add consumer");
    by_id[&format!("{}:video_out_tee_0", INSTANCE)]
        .link(&consumer)
        .expect("link the slot to its consumer");
    let (_, config) = ctx
        .take_whip_endpoint_configs()
        .into_iter()
        .next()
        .expect("the WHIP input registered an endpoint config");
    flow.set_state(gst::State::Playing).expect("flow plays");

    // What the session manager does when a publisher POSTs.
    let slot = config.allocate_slot("publisher").expect("a free slot");
    let (cleanup_tx, _cleanup_rx) = tokio::sync::mpsc::unbounded_channel();
    let session = create_whipserversrc_for_session(
        &config,
        slot,
        cleanup_tx,
        Arc::new(AtomicBool::new(false)),
    )
    .expect("session starts");

    let first = request(session.port, "POST", OFFER);
    assert!(
        first.contains(" 201 "),
        "the publisher got no answer: {:?}",
        first
    );

    let webrtcbin = session
        .session_pipeline
        .iterate_recurse()
        .into_iter()
        .flatten()
        .find(|e| {
            e.factory()
                .map(|f| f.name() == "webrtcbin")
                .unwrap_or(false)
        })
        .expect("the session's webrtcbin");
    assert_eq!(
        webrtcbin.property::<WebRTCICEGatheringState>("ice-gathering-state"),
        WebRTCICEGatheringState::Complete,
        "the answer goes out on the first complete"
    );

    // What the signaller sees when gathering completes again. Without the
    // guard this aborts the test binary.
    webrtcbin.notify("ice-gathering-state");
    webrtcbin.notify("ice-gathering-state");

    // OPTIONS takes the signaller's settings lock: a poisoned lock panics the
    // handler and the connection closes without a status line.
    let after = request(session.port, "OPTIONS", "");
    assert!(
        after.starts_with("HTTP/1.1 2"),
        "the signaller does not answer after the repeated complete: {:?}",
        after
    );

    WhipSessionManager::teardown_session_pipeline(&session.session_pipeline);
    let _ = flow.set_state(gst::State::Null);
}
