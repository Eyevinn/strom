//! A second source pad on a WHIP Input session's `webrtcbin`, which
//! `whipserversrc` does not expose, does not stop the video (#1730).
//!
//! In CI the video has stopped with the first RED packet to reach the session's
//! `rtpptdemux`. A publisher cannot be made to send one: `webrtcbin` takes RED
//! apart before the jitterbuffer, and why a packet sometimes gets past that is
//! not known. So each cycle puts the RED payload type on one H.264 packet of a
//! real `whipclientsink` session on its way into `rtpptdemux`. Everything from
//! there on is what the failing runs had: a new `rtpptdemux` pad, a new
//! `webrtcbin` source pad and nothing of `whipserversrc`'s to link it.

use crate::common;
use crate::common::bounded::run_within;
use crate::whip_input_codec_refusal_test::{decoding_flow, within, REQUIRED, REQUIRED_FOR_MEDIA};

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::Router;
use gstreamer as gst;
use gstreamer::prelude::*;
use strom::state::AppState;

/// Publish cycles, each on a new flow pipeline, session and publisher.
const CYCLES: usize = 30;

/// The H.264 packet, counted at `rtpptdemux`, that is given the RED payload
/// type. Late enough that `whipserversrc` has its video pad.
const DIVERTED_PACKET: usize = 30;

/// Decoded frames a cycle waits for after the diverted packet. More than the
/// [`DIVERTED_PACKET`] packets before it can hold, so frames still on their way
/// through the slot cannot make up the number.
const FRAMES_AFTER: usize = DIVERTED_PACKET;

/// One cycle's counters.
#[derive(Default)]
struct Cycle {
    frames: AtomicUsize,
    h264_packets: AtomicUsize,
    diverted: AtomicBool,
    frames_when_diverted: AtomicUsize,
    session: Mutex<Option<gst::glib::WeakRef<gst::Pipeline>>>,
}

struct Tap {
    app: AppState,
    endpoint_id: String,
    cycle: Mutex<Option<Arc<Cycle>>>,
}

/// The payload type `answer` gives to the encoding `name`.
fn payload_type(answer: &str, name: &str) -> Option<u8> {
    answer.lines().find_map(|line| {
        let (pt, encoding) = line.strip_prefix("a=rtpmap:")?.split_once(' ')?;
        let (encoding, _) = encoding.split_once('/')?;
        if encoding.eq_ignore_ascii_case(name) {
            pt.parse().ok()
        } else {
            None
        }
    })
}

/// Give one packet of `h264` the payload type `red` on its way into the
/// session's `rtpptdemux`, which is added with the first RTP packet.
fn divert_one_packet(session: &gst::Pipeline, cycle: &Arc<Cycle>, h264: u8, red: u8) {
    let cycle = cycle.clone();
    session.connect("deep-element-added", false, move |values| {
        let element = values.get(2).and_then(|v| v.get::<gst::Element>().ok())?;
        if !element.factory().is_some_and(|f| f.name() == "rtpptdemux") {
            return None;
        }
        let pad = element.static_pad("sink")?;
        let cycle = cycle.clone();
        // A buffer probe: the payload type of one packet is rewritten, and only
        // a buffer probe can reach it.
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if cycle.diverted.load(Ordering::Relaxed) {
                return gst::PadProbeReturn::Ok;
            }
            let Some(buffer) = info.buffer_mut() else {
                return gst::PadProbeReturn::Ok;
            };
            let is_h264 = buffer
                .map_readable()
                .is_ok_and(|map| map.len() > 1 && map[1] & 0x7f == h264);
            if !is_h264
                || cycle.h264_packets.fetch_add(1, Ordering::Relaxed) + 1 < DIVERTED_PACKET
            {
                return gst::PadProbeReturn::Ok;
            }
            if let Ok(mut map) = buffer.make_mut().map_writable() {
                // The second byte of the RTP header: marker bit, payload type.
                map[1] = (map[1] & 0x80) | red;
                cycle
                    .frames_when_diverted
                    .store(cycle.frames.load(Ordering::Relaxed), Ordering::Relaxed);
                cycle.diverted.store(true, Ordering::Release);
            }
            gst::PadProbeReturn::Ok
        });
        None
    });
}

/// Set up the diversion for a session before the publisher has its answer, so
/// no media has reached the session yet.
async fn watch_new_session(tap: Arc<Tap>, request: Request<Body>, next: Next) -> Response {
    let is_offer = request.method() == Method::POST && request.uri().path().starts_with("/whip/");
    let response = next.run(request).await;
    if !is_offer || response.status() != StatusCode::CREATED {
        return response;
    }
    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("response body");
    let answer = String::from_utf8_lossy(&body).into_owned();
    let h264 = payload_type(&answer, "H264").expect("the answer takes H.264");
    let red = payload_type(&answer, "red").expect("the answer takes RED");
    let cycle = tap.cycle.lock().unwrap().clone().expect("a cycle");
    let manager = tap.app.whip_session_manager();
    for session in manager.sessions_for_endpoint(&tap.endpoint_id) {
        divert_one_packet(&session.pipeline, &cycle, h264, red);
        *cycle.session.lock().unwrap() = Some(session.pipeline.downgrade());
    }
    Response::from_parts(parts, Body::from(body))
}

/// The source pads of the session's `webrtcbin`: name, whether it is linked and
/// the last flow result.
fn webrtcbin_source_pads(cycle: &Cycle) -> Vec<(String, bool, String)> {
    let session = cycle.session.lock().unwrap();
    let Some(session) = session.as_ref().and_then(|weak| weak.upgrade()) else {
        return Vec::new();
    };
    session
        .iterate_recurse()
        .into_iter()
        .flatten()
        .filter(|element| element.factory().is_some_and(|f| f.name() == "webrtcbin"))
        .flat_map(|webrtcbin| webrtcbin.src_pads())
        .map(|pad| {
            (
                pad.name().to_string(),
                pad.is_linked(),
                format!("{:?}", pad.last_flow_result()),
            )
        })
        .collect()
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

#[test]
fn a_webrtcbin_pad_nobody_exposes_does_not_stop_the_video() {
    gst::init().expect("gstreamer init");
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED) || !common::plugins_available(REQUIRED_FOR_MEDIA) {
        return;
    }
    run_within(Duration::from_secs(600), |progress| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        runtime.block_on(async {
            let endpoint_id = "unused-pad";
            let state = common::state::new();
            let flow = decoding_flow(endpoint_id);
            let flow_id = flow.id;
            state.upsert_flow(flow).await.expect("upsert_flow failed");

            let tap = Arc::new(Tap {
                app: state.app(),
                endpoint_id: endpoint_id.to_string(),
                cycle: Mutex::new(None),
            });
            let watcher = tap.clone();
            let router: Router = strom::create_app_with_state(state.app()).await;
            let app = router.layer(middleware::from_fn(
                move |request: Request<Body>, next: Next| {
                    watch_new_session(watcher.clone(), request, next)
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

            for number in 0..CYCLES {
                let cycle = Arc::new(Cycle::default());
                *tap.cycle.lock().unwrap() = Some(cycle.clone());

                progress.at(format!("cycle {number}: start_flow"));
                within("start_flow", state.start_flow(&flow_id))
                    .await
                    .expect("start_flow failed");
                // The reference into the flow is dropped before it stops.
                let sink = state
                    .whip_session_manager()
                    .get_endpoint_config(endpoint_id)
                    .expect("start_flow registers the endpoint")
                    .pipeline_weak
                    .upgrade()
                    .and_then(|pipeline| pipeline.by_name("sink"))
                    .expect("the flow's sink");
                let counter = cycle.clone();
                sink.connect("handoff", false, move |_| {
                    counter.frames.fetch_add(1, Ordering::Relaxed);
                    None
                });

                progress.at(format!("cycle {number}: publisher start"));
                let url = url.clone();
                let publisher = within(
                    "publisher start",
                    tokio::task::spawn_blocking(move || start_publisher(&url)),
                )
                .await
                .expect("publisher start panicked");

                progress.at(format!("cycle {number}: waiting for decoded video"));
                let enough = || {
                    cycle.diverted.load(Ordering::Acquire)
                        && cycle.frames.load(Ordering::Relaxed)
                            >= cycle.frames_when_diverted.load(Ordering::Relaxed) + FRAMES_AFTER
                };
                let deadline = Instant::now() + Duration::from_secs(30);
                while !enough() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }

                let pads = webrtcbin_source_pads(&cycle);
                assert!(
                    cycle.diverted.load(Ordering::Acquire),
                    "cycle {number}: no packet was given the RED payload type: {} H.264 \
                     packet(s) reached rtpptdemux; webrtcbin source pads {pads:?}",
                    cycle.h264_packets.load(Ordering::Relaxed)
                );
                assert!(
                    enough(),
                    "cycle {number}: the video stopped after the RED packet: {} decoded \
                     frame(s), {} when it was sent; webrtcbin source pads (name, linked, \
                     last flow result) {pads:?}",
                    cycle.frames.load(Ordering::Relaxed),
                    cycle.frames_when_diverted.load(Ordering::Relaxed)
                );
                // Without a second pad the cycle has shown nothing.
                assert!(
                    pads.len() >= 2 && pads.iter().all(|(_, linked, _)| *linked),
                    "cycle {number}: expected a second, drained webrtcbin source pad, got {pads:?}"
                );
                drop(sink);

                progress.at(format!("cycle {number}: publisher stop"));
                within(
                    "publisher stop",
                    tokio::task::spawn_blocking(move || publisher.set_state(gst::State::Null)),
                )
                .await
                .expect("publisher stop panicked")
                .expect("publisher stops");

                progress.at(format!("cycle {number}: stop_flow"));
                within("stop_flow", state.stop_flow(&flow_id))
                    .await
                    .expect("stop_flow failed");
            }
        });
    });
}
