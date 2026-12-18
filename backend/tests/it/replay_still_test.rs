//! A replay still over REST (`GET /api/flows/{id}/replay-still/{source_id}`),
//! against a stand-in TAMS gateway that serves one segment of H.264 with
//! B-frames in MPEG-TS: the flow's offset is applied to the time, the frame is
//! a JPEG that changes from frame to frame, and each refusal has its own
//! status and code. Taking a still adds no flow and leaves none behind.
//!
//! The one-at-a-time limit and the frame choice are tested in the library
//! (`replay/still.rs`), where the limit can be a local one.

use crate::common;

use axum::body::to_bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use strom::api::replay::replay_still;
use strom::blocks::builtin::mediaplayer::replay::timeline::{self, PlayerConfig, PlayerStats};
use strom::state::AppState;
use strom_types::api::ErrorResponse;
use strom_types::block::{BlockInstance, Position};
use strom_types::mediaplayer::MEDIA_PLAYER_BLOCK_ID;
use strom_types::replay::ReplayStillQuery;
use strom_types::{Flow, FlowId, PropertyValue};

const SOURCE: &str = "6f1b5a3e-0f0c-4a9e-9f5d-0b6a1c2d3e4f";
const OTHER: &str = "0a0a0a0a-0a0a-4a0a-8a0a-0a0a0a0a0a0a";
const BASE: i64 = 1_800_000_000_000_000_000;
const FRAME: i64 = 40_000_000;
const OFFSET_MS: i64 = 2000;

type Refused = (StatusCode, Json<ErrorResponse>);

/// One second of a moving ball at 25 fps: H.264 with B-frames (x264enc
/// `bframes=2`; `tune=zerolatency` would make none) in MPEG-TS.
fn ball_ts() -> Vec<u8> {
    let desc = "videotestsrc pattern=ball num-buffers=25 ! \
                video/x-raw,width=320,height=240,framerate=25/1 ! \
                x264enc bframes=2 key-int-max=25 ! h264parse ! mpegtsmux ! \
                appsink name=sink sync=false";
    let p = gst::parse::launch(desc)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let sink = p
        .by_name("sink")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    p.set_state(gst::State::Playing).unwrap();
    let mut out = Vec::new();
    while let Ok(s) = sink.pull_sample() {
        out.extend_from_slice(&s.buffer().unwrap().map_readable().unwrap());
    }
    p.set_state(gst::State::Null).unwrap();
    out
}

/// A TAMS gateway with one flow (`SOURCE`) and one segment, `[BASE, BASE+1 s)`.
async fn gateway(segment: Vec<u8>) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let flow = serde_json::json!({
        "container": "video/mp2t",
        "essence_parameters": {"frame_rate": {"numerator": 25, "denominator": 1}},
    });
    let segments = serde_json::json!([{
        "object_id": "obj-1",
        "timerange": "[1800000000:0_1800000001:0)",
        "get_urls": [{"url": format!("http://{}/object", addr)}],
    }]);
    let app = Router::new()
        .route(
            "/flows/{id}",
            get(move |Path(id): Path<String>| {
                let flow = flow.clone();
                async move {
                    if id == SOURCE {
                        Ok(Json(flow))
                    } else {
                        Err(StatusCode::NOT_FOUND)
                    }
                }
            }),
        )
        .route(
            "/flows/{id}/segments",
            get(move || {
                let segments = segments.clone();
                async move { Json(segments) }
            }),
        )
        .route(
            "/object",
            get(move || {
                let segment = segment.clone();
                async move { segment }
            }),
        );
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

fn player(source: String) -> BlockInstance {
    BlockInstance {
        id: "p".to_string(),
        block_definition_id: MEDIA_PLAYER_BLOCK_ID.to_string(),
        name: None,
        properties: HashMap::from([
            ("mode".to_string(), PropertyValue::String("timeline".into())),
            ("source".to_string(), PropertyValue::String(source)),
        ]),
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    }
}

async fn still(
    state: &AppState,
    flow: FlowId,
    source: &str,
    t: Option<i64>,
) -> Result<Response, Refused> {
    replay_still(
        State(state.clone()),
        Path((flow, source.to_string())),
        Query(ReplayStillQuery {
            t: t.map(|t| t.to_string()),
            utc: None,
        }),
    )
    .await
}

async fn jpeg_of(state: &AppState, flow: FlowId, t: i64) -> Vec<u8> {
    let resp = still(state, flow, SOURCE, Some(t)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/jpeg");
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&body[..2], &[0xFF, 0xD8], "not a JPEG");
    body.to_vec()
}

fn refused(r: Result<Response, Refused>) -> (StatusCode, String) {
    let (status, Json(e)) = r.unwrap_err();
    (status, e.error)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_still_over_rest() {
    gst::init().unwrap();
    let addr = gateway(ball_ts()).await;
    let state = common::state::new().app();
    let mut flow = Flow::new("still");
    flow.blocks
        .push(player(format!("tams+http://{}/flows/{}", addr, SOURCE)));
    flow.properties.source_offsets_ms = BTreeMap::from([(SOURCE.to_string(), OFFSET_MS)]);
    let id = flow.id;
    state.upsert_flow(flow).await.unwrap();
    let flows_before: Vec<FlowId> = state.get_flows().await.iter().map(|f| f.id).collect();

    // The flow has no running replay player yet.
    let t = BASE + OFFSET_MS * 1_000_000 + 3 * FRAME;
    assert_eq!(
        refused(still(&state, id, SOURCE, Some(t)).await),
        (StatusCode::CONFLICT, "not_running".to_string())
    );

    let tl = timeline::get_or_create(id, "g");
    let p = Arc::new(PlayerStats::with_config(
        "p",
        PlayerConfig {
            source_id: Some(SOURCE.into()),
            flow_id: Some(id),
            ..Default::default()
        },
    ));
    tl.register_player(&p);

    // The offset is taken off the time: group time `t` is source frame 3.
    // The ball moves, so another frame is another picture, and a time inside
    // the same frame gives the same one.
    let three = jpeg_of(&state, id, t + 1).await;
    assert_eq!(jpeg_of(&state, id, t + 30_000_000).await, three);
    assert_ne!(jpeg_of(&state, id, t + FRAME).await, three);
    // The first and the last frame of the segment.
    jpeg_of(&state, id, BASE + OFFSET_MS * 1_000_000).await;
    jpeg_of(
        &state,
        id,
        BASE + OFFSET_MS * 1_000_000 + 24 * FRAME + 39_000_000,
    )
    .await;

    // The same instant without the offset is before the media.
    assert_eq!(
        refused(still(&state, id, SOURCE, Some(BASE + 3 * FRAME)).await),
        (StatusCode::NOT_FOUND, "out_of_range".to_string())
    );
    let after = BASE + OFFSET_MS * 1_000_000 + 5_000_000_000;
    assert_eq!(
        refused(still(&state, id, SOURCE, Some(after)).await),
        (StatusCode::NOT_FOUND, "out_of_range".to_string())
    );
    // No time, a source the store does not know, an id that is no UUID, a
    // flow that does not exist.
    assert_eq!(
        refused(still(&state, id, SOURCE, None).await),
        (StatusCode::BAD_REQUEST, "invalid".to_string())
    );
    assert_eq!(
        refused(still(&state, id, OTHER, Some(t)).await),
        (StatusCode::NOT_FOUND, "unknown_source".to_string())
    );
    assert_eq!(
        refused(still(&state, id, "../x", Some(t)).await).0,
        StatusCode::BAD_REQUEST
    );
    let (status, _) = refused(still(&state, uuid::Uuid::new_v4(), SOURCE, Some(t)).await);
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Nothing was added to the flow list, and no group of ours remains
    // beyond the one the test made.
    let flows_after: Vec<FlowId> = state.get_flows().await.iter().map(|f| f.id).collect();
    assert_eq!(flows_after, flows_before);
    assert_eq!(timeline::running(Some(id)).len(), 1);
    tl.unregister_player(&p);
    drop(tl);
}

/// A flow whose replay player is not on a TAMS source has no access to read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flow_without_a_tams_player_is_refused() {
    gst::init().unwrap();
    let state = common::state::new().app();
    let mut flow = Flow::new("local");
    flow.blocks.push(player("/media/dir".to_string()));
    let id = flow.id;
    state.upsert_flow(flow).await.unwrap();
    let tl = timeline::get_or_create(id, "g");
    let p = Arc::new(PlayerStats::with_config(
        "p",
        PlayerConfig {
            flow_id: Some(id),
            ..Default::default()
        },
    ));
    tl.register_player(&p);
    assert_eq!(
        refused(still(&state, id, SOURCE, Some(BASE)).await),
        (StatusCode::CONFLICT, "no_tams_source".to_string())
    );
    tl.unregister_player(&p);
    drop(tl);
}
