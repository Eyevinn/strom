//! A WHIP Input refuses a publisher whose video it cannot take (#1700).
//!
//! The offers are hand-written and POSTed through the app's router to a running
//! flow's endpoint, so no browser and no encoder are needed. What is not
//! covered: that the accepted offer goes on to give a decoded picture.

use crate::common;

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use gstreamer as gst;
use strom_types::block::{BlockInstance, Position};
use strom_types::{Flow, PropertyValue};
use tower::ServiceExt;

const BLOCK_ID: &str = "whip";

/// Skipping on a missing element passes green and guards nothing, so CI sets
/// `STROM_REQUIRE_GST_PLUGINS=1` to turn a skip into a failure.
const REQUIRED: &[&str] = &[
    "whipserversrc",
    "webrtcbin",
    "nicesrc",
    "nicesink",
    "dtlssrtpenc",
    "appsrc",
    "decodebin",
    "tee",
];

/// A publisher's offer with one video section carrying `codecs`, as
/// `(payload type, encoding name)`. The ICE and DTLS values are syntactically
/// valid and never used.
fn video_offer(codecs: &[(u8, &str)]) -> String {
    let payloads: Vec<String> = codecs.iter().map(|(pt, _)| pt.to_string()).collect();
    let mut sdp = format!(
        "v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
a=msid-semantic: WMS stream0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF {}\r\n\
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
a=rtcp-rsize\r\n",
        payloads.join(" ")
    );
    for (pt, name) in codecs {
        sdp.push_str(&format!(
            "a=rtpmap:{pt} {name}/90000\r\na=rtcp-fb:{pt} nack\r\na=rtcp-fb:{pt} nack pli\r\n"
        ));
        if *name == "H264" {
            sdp.push_str(&format!(
                "a=fmtp:{pt} level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n"
            ));
        }
    }
    sdp.push_str("a=ssrc:2002 cname:test\r\na=ssrc:2002 msid:stream0 track0\r\n");
    sdp
}

/// A video-only WHIP Input with one slot.
fn whip_flow(endpoint_id: &str) -> Flow {
    let mut flow = Flow::new("whip_input_codec_refusal");
    let properties = HashMap::from([
        (
            "endpoint_id".to_string(),
            PropertyValue::String(endpoint_id.to_string()),
        ),
        (
            "mode".to_string(),
            PropertyValue::String("video".to_string()),
        ),
        ("max_sessions".to_string(), PropertyValue::Int(1)),
    ]);
    flow.blocks.push(BlockInstance {
        id: BLOCK_ID.to_string(),
        block_definition_id: "builtin.whip_input".to_string(),
        name: None,
        properties,
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    flow
}

/// POST `offer` to the endpoint and return the status and the body.
async fn post_offer(router: &Router, endpoint_id: &str, offer: String) -> (StatusCode, String) {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/whip/{endpoint_id}"))
        .header("content-type", "application/sdp")
        .body(Body::from(offer))
        .expect("request");
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        router.clone().oneshot(request),
    )
    .await
    .expect("the WHIP POST did not answer within 60 s")
    .expect("router answers");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_in_an_unsupported_codec_is_refused_and_the_slot_freed() {
    gst::init().expect("gstreamer init");
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let endpoint_id = "codec-refused";
    let state = common::state::new();
    let flow = whip_flow(endpoint_id);
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert_flow failed");
    state.start_flow(&flow_id).await.expect("start_flow failed");
    let router = strom::create_app_with_state(state.app()).await;
    let config = state
        .whip_session_manager()
        .get_endpoint_config(endpoint_id)
        .expect("start_flow registers the endpoint");

    for codec in ["VP8", "VP9", "H265"] {
        let offer = video_offer(&[(96, codec)]);
        let (status, body) = post_offer(&router, endpoint_id, offer).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{codec}: {body}");
        assert!(
            body.contains("H264"),
            "{codec}: the refusal does not name the supported codecs: {body}"
        );
        // The endpoint has one slot: it is free only if the refusal gave it back.
        let slot = config.allocate_slot("probe");
        assert_eq!(slot, Some(0), "{codec}: the refused POST kept its slot");
        config.release_slot(0, "probe");
    }

    state.stop_flow(&flow_id).await.expect("stop_flow failed");
}

/// Guards against refusing too much. It does not show a picture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offer_with_vp8_and_h264_is_answered_with_h264() {
    gst::init().expect("gstreamer init");
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let endpoint_id = "codec-mixed";
    let state = common::state::new();
    let flow = whip_flow(endpoint_id);
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert_flow failed");
    state.start_flow(&flow_id).await.expect("start_flow failed");
    let router = strom::create_app_with_state(state.app()).await;

    // VP8 first, as the publisher's preference.
    let offer = video_offer(&[(96, "VP8"), (102, "H264")]);
    let (status, answer) = post_offer(&router, endpoint_id, offer).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert!(answer.contains("H264/90000"), "no H.264 in: {answer}");
    assert!(!answer.contains("VP8/90000"), "VP8 answered: {answer}");

    state.stop_flow(&flow_id).await.expect("stop_flow failed");
}
