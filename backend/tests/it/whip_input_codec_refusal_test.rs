//! A WHIP Input refuses a publisher whose video it cannot take, and takes one
//! that offers H.264 among other codecs (#1700).
//!
//! The refused offers are hand-written and POSTed through the app's router to a
//! running flow's endpoint, so no browser and no encoder are needed.
//!
//! The mixed offer is a real `whipclientsink` publisher's H.264 offer with VP8
//! added, as the first choice, on its way to the endpoint. That makes the offer
//! the same on every GStreamer version, and the publisher's H.264 has to come
//! out of the block decoded. It passes with or without the refusal: it guards
//! against refusing too much.

use crate::common;
use crate::common::bounded::{run_within, Progress};

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::Router;
use gstreamer as gst;
use gstreamer::prelude::*;
use strom_types::block::{BlockInstance, Position};
use strom_types::element::{Element, Link};
use strom_types::{Flow, FlowId, PropertyValue};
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
        Duration::from_secs(60),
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

/// Elements the publisher and the decoded output need on top of [`REQUIRED`].
const REQUIRED_FOR_MEDIA: &[&str] = &[
    "videotestsrc",
    "x264enc",
    "h264parse",
    "rtph264pay",
    "rtph264depay",
    "avdec_h264",
    "whipclientsink",
    "fakesink",
];

/// Publish cycles, each on a new flow pipeline, session and publisher.
const CYCLES: usize = 30;

/// Decoded frames a cycle waits for.
const FRAMES: usize = 10;

/// What one POST of an offer carried to the endpoint and got back.
struct Exchange {
    offer: String,
    status: StatusCode,
    answer: String,
}

/// `offer` with VP8 added to its video section, as the preferred codec.
fn add_vp8(offer: &str) -> String {
    let mut lines: Vec<String> = offer.lines().map(str::to_string).collect();
    let video = lines
        .iter()
        .position(|line| line.starts_with("m=video "))
        .expect("the offer has video");
    let end = lines[video + 1..]
        .iter()
        .position(|line| line.starts_with("m="))
        .map_or(lines.len(), |index| video + 1 + index);
    let payload = (96..=127)
        .find(|pt| !offer.contains(&format!("a=rtpmap:{pt} ")))
        .expect("a free payload type");
    lines.insert(end, format!("a=rtpmap:{payload} VP8/90000"));
    // "m=video <port> <proto> <payload type> ..."
    let mut media: Vec<String> = lines[video].split(' ').map(str::to_string).collect();
    media.insert(3, payload.to_string());
    lines[video] = media.join(" ");
    lines.join("\r\n") + "\r\n"
}

/// Add VP8 to every offer on its way to the endpoint, and record the exchange.
async fn offer_vp8_too(
    seen: Arc<Mutex<Vec<Exchange>>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if request.method() != Method::POST || !request.uri().path().starts_with("/whip/") {
        return next.run(request).await;
    }
    let (mut parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("request body");
    let offer = add_vp8(&String::from_utf8_lossy(&body));
    parts.headers.remove(header::CONTENT_LENGTH);
    let response = next
        .run(Request::from_parts(parts, Body::from(offer.clone())))
        .await;

    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("response body");
    seen.lock().unwrap().push(Exchange {
        offer,
        status: parts.status,
        answer: String::from_utf8_lossy(&body).into_owned(),
    });
    Response::from_parts(parts, Body::from(body))
}

/// Await `future`, or fail naming it.
async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .unwrap_or_else(|_| panic!("{what} did not finish within 30 s"))
}

/// A WHIP publisher: H.264 from a test source into `whipclientsink`.
fn start_publisher(url: &str) -> gst::Pipeline {
    let publisher = gst::parse::launch(
        "videotestsrc is-live=true ! video/x-raw,format=I420,width=320,height=240,framerate=30/1 \
         ! x264enc tune=zerolatency key-int-max=15 bframes=0 speed-preset=ultrafast \
         ! h264parse ! whipclientsink name=pub",
    )
    .expect("publisher pipeline")
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = publisher.by_name("pub").unwrap();
    sink.set_property("stun-server", None::<&str>);
    sink.property::<gst::glib::Object>("signaller")
        .set_property("whip-endpoint", url);
    publisher
        .set_state(gst::State::Playing)
        .expect("publisher plays");
    publisher
}

/// [`whip_flow`] with decoding on and its video going into a `fakesink`.
fn decoding_flow(endpoint_id: &str) -> Flow {
    let mut flow = whip_flow(endpoint_id);
    flow.blocks[0]
        .properties
        .insert("decode".to_string(), PropertyValue::Bool(true));
    flow.elements.push(Element {
        id: "sink".to_string(),
        element_type: "fakesink".to_string(),
        properties: [
            ("async".to_string(), PropertyValue::Bool(false)),
            ("signal-handoffs".to_string(), PropertyValue::Bool(true)),
        ]
        .into_iter()
        .collect(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    });
    flow.links.push(Link {
        from: format!("{BLOCK_ID}:video_out"),
        to: "sink:sink".to_string(),
    });
    flow
}

/// Start the flow, publish to it until decoded video leaves the block, and take
/// both down again.
async fn publish_once(
    state: &common::state::TestState,
    flow_id: FlowId,
    endpoint_id: &str,
    url: String,
    seen: &Mutex<Vec<Exchange>>,
    progress: &Progress,
    cycle: usize,
) {
    progress.at(format!("cycle {cycle}: start_flow"));
    within("start_flow", state.start_flow(&flow_id))
        .await
        .expect("start_flow failed");

    let frames = Arc::new(AtomicUsize::new(0));
    // The references into the flow are dropped before it stops.
    let sink = {
        let config = state
            .whip_session_manager()
            .get_endpoint_config(endpoint_id)
            .expect("start_flow registers the endpoint");
        let pipeline = config.pipeline_weak.upgrade().expect("the flow pipeline");
        pipeline.by_name("sink").expect("the flow's sink")
    };
    let counter = frames.clone();
    sink.connect("handoff", false, move |_| {
        counter.fetch_add(1, Ordering::Relaxed);
        None
    });

    progress.at(format!("cycle {cycle}: publisher start"));
    let publisher = within(
        "publisher start",
        tokio::task::spawn_blocking(move || start_publisher(&url)),
    )
    .await
    .expect("publisher start panicked");

    progress.at(format!("cycle {cycle}: waiting for decoded video"));
    let deadline = Instant::now() + Duration::from_secs(30);
    while frames.load(Ordering::Relaxed) < FRAMES && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    {
        let seen = seen.lock().unwrap();
        let exchange = seen
            .last()
            .unwrap_or_else(|| panic!("cycle {cycle}: the publisher sent no offer"));
        assert!(
            exchange.offer.contains("VP8/90000") && exchange.offer.contains("H264/90000"),
            "cycle {cycle}: not a VP8 + H.264 offer: {}",
            exchange.offer
        );
        assert_eq!(
            exchange.status,
            StatusCode::CREATED,
            "cycle {cycle}: {}",
            exchange.answer
        );
        assert!(
            exchange.answer.contains("H264/90000") && !exchange.answer.contains("VP8/90000"),
            "cycle {cycle}: not answered with H.264 alone: {}",
            exchange.answer
        );
    }
    let decoded = frames.load(Ordering::Relaxed);
    assert!(
        decoded >= FRAMES,
        "cycle {cycle}: {decoded} decoded frame(s) left the WHIP Input in 30 s, wanted {FRAMES}"
    );
    let caps = sink
        .static_pad("sink")
        .and_then(|pad| pad.current_caps())
        .expect("the sink negotiated");
    assert!(
        caps.structure(0).is_some_and(|s| s.has_name("video/x-raw")),
        "cycle {cycle}: not decoded video: {caps}"
    );
    drop(sink);

    progress.at(format!("cycle {cycle}: publisher stop"));
    within(
        "publisher stop",
        tokio::task::spawn_blocking(move || publisher.set_state(gst::State::Null)),
    )
    .await
    .expect("publisher stop panicked")
    .expect("publisher stops");

    progress.at(format!("cycle {cycle}: stop_flow"));
    within("stop_flow", state.stop_flow(&flow_id))
        .await
        .expect("stop_flow failed");
}

#[test]
fn an_offer_with_vp8_and_h264_gives_decoded_video() {
    gst::init().expect("gstreamer init");
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED) || !common::plugins_available(REQUIRED_FOR_MEDIA) {
        return;
    }
    // The cycles take far longer than `run_bounded` allows one scenario.
    run_within(Duration::from_secs(600), |progress| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        runtime.block_on(async {
            let endpoint_id = "codec-mixed";
            let state = common::state::new();
            let flow = decoding_flow(endpoint_id);
            let flow_id = flow.id;
            state.upsert_flow(flow).await.expect("upsert_flow failed");

            let seen = Arc::new(Mutex::new(Vec::new()));
            let recorded = seen.clone();
            let router: Router = strom::create_app_with_state(state.app()).await;
            let app = router.layer(middleware::from_fn(
                move |request: Request<Body>, next: Next| {
                    offer_vp8_too(recorded.clone(), request, next)
                },
            ));
            let port = common::listener_port();
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .expect("listen");
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let url = format!("http://127.0.0.1:{port}/whip/{endpoint_id}");

            for cycle in 0..CYCLES {
                publish_once(
                    &state,
                    flow_id,
                    endpoint_id,
                    url.clone(),
                    &seen,
                    progress,
                    cycle,
                )
                .await;
            }
        });
    });
}
