//! Regression test for the Media Player's REST state after the last clip: a
//! playlist that does not loop and has played to its end reads `stopped`, not
//! `playing` (#1348).

use crate::common;
use crate::common::media_player::{
    build_player_flow, run_glib_main_loop, write_h264_clip, BLOCK_ID,
};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gstreamer::prelude::*;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use strom::blocks::builtin::mediaplayer::{MediaPlayerKey, MEDIA_PLAYER_REGISTRY};
use strom_types::PropertyValue;
use tower::ServiceExt;

/// 2 s at 25 fps.
const CLIP_FRAMES: u32 = 50;
/// The clip has all but played out once this many frames reached the sink.
const NEARLY_ALL: usize = CLIP_FRAMES as usize - 5;

async fn call(app: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> Value {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(match body {
            Some(b) => Body::from(b.to_string()),
            None => Body::empty(),
        })
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(30), app.clone().oneshot(request))
        .await
        .unwrap_or_else(|_| panic!("{} {} did not answer", method, uri))
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::OK, "{} {}: {:?}", method, uri, bytes);
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// The frames that reached the flow's sink, and when the latest did.
struct Frames {
    count: AtomicUsize,
    epoch: Instant,
    last_ms: AtomicU64,
}

impl Frames {
    fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    fn since_last(&self) -> Duration {
        self.epoch
            .elapsed()
            .saturating_sub(Duration::from_millis(self.last_ms.load(Ordering::SeqCst)))
    }
}

/// A running player with an empty playlist, driven through the REST API.
struct Rig {
    state: common::state::TestState,
    app: axum::Router,
    flow_id: strom_types::FlowId,
    base: String,
    frames: Arc<Frames>,
}

impl Rig {
    async fn start(name: &str, loop_playlist: bool) -> Self {
        let state = common::state::new();
        let mut flow = build_player_flow(name, &[]);
        flow.blocks[0].properties.insert(
            "loop_playlist".to_string(),
            PropertyValue::Bool(loop_playlist),
        );
        // With nothing to play yet, the sink must not wait for a preroll.
        flow.elements[0]
            .properties
            .insert("async".to_string(), PropertyValue::Bool(false));
        let flow_id = flow.id;
        tokio::time::timeout(Duration::from_secs(30), state.upsert_flow(flow))
            .await
            .expect("upsert_flow did not answer")
            .expect("upsert_flow failed");
        tokio::time::timeout(Duration::from_secs(30), state.start_flow(&flow_id))
            .await
            .expect("start_flow did not answer")
            .expect("start_flow failed");
        // Until the flow plays, the player has no clock and only prerolls.
        tokio::time::sleep(Duration::from_secs(1)).await;

        let player = MEDIA_PLAYER_REGISTRY
            .get(&MediaPlayerKey {
                flow_id,
                block_id: BLOCK_ID.to_string(),
            })
            .expect("the Media Player registered");
        // The flow's pipeline is found through the appsrc.
        let pipeline = player
            .video_appsrcs
            .first()
            .and_then(|src| src.parent())
            .and_downcast::<gstreamer::Pipeline>()
            .expect("the flow's pipeline");
        let frames = Arc::new(Frames {
            count: AtomicUsize::new(0),
            epoch: Instant::now(),
            last_ms: AtomicU64::new(0),
        });
        let seen = Arc::clone(&frames);
        pipeline
            .by_name("sink")
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gstreamer::PadProbeType::BUFFER, move |_, _| {
                seen.last_ms
                    .store(seen.epoch.elapsed().as_millis() as u64, Ordering::SeqCst);
                seen.count.fetch_add(1, Ordering::SeqCst);
                gstreamer::PadProbeReturn::Ok
            });

        let app = strom::create_app_with_state(state.app()).await;
        Self {
            state,
            app,
            flow_id,
            base: format!("/api/flows/{}/blocks/{}/player", flow_id, BLOCK_ID),
            frames,
        }
    }

    async fn post(&self, route: &str, body: Value) {
        let uri = format!("{}/{}", self.base, route);
        call(&self.app, "POST", &uri, Some(body)).await;
    }

    async fn player_state(&self) -> String {
        let uri = format!("{}/state", self.base);
        let body = call(&self.app, "GET", &uri, None).await;
        body["state"].as_str().expect("a state").to_string()
    }

    /// Wait for the clip to play to its end: `playing` until then, `stopped`
    /// no later than 1 s after its last frame.
    async fn plays_to_the_end(&self, frames_before: usize, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let state = self.player_state().await;
            if state == "stopped" {
                break;
            }
            assert_eq!(state, "playing", "{}", what);
            let played = self.frames.count() - frames_before;
            assert!(
                played < NEARLY_ALL || self.frames.since_last() < Duration::from_secs(1),
                "{}: still playing 1 s after the last of {} frames",
                what,
                played
            );
            assert!(Instant::now() < deadline, "{}: never stopped", what);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Stopped because the clip ran out, not before it played.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let played = self.frames.count() - frames_before;
        assert!(
            played >= NEARLY_ALL,
            "{}: stopped after {} frames",
            what,
            played
        );
    }

    async fn stop_flow(self) {
        let stop = self.state.stop_flow(&self.flow_id);
        tokio::time::timeout(Duration::from_secs(30), stop)
            .await
            .expect("stop_flow did not answer")
            .expect("stop_flow failed");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_playlist_that_has_played_to_its_end_reads_stopped() {
    gstreamer::init().unwrap();
    run_glib_main_loop();
    let dir = tempfile::tempdir().unwrap();
    let clip = write_h264_clip(dir.path(), "ended.mp4", CLIP_FRAMES);
    let rig = Rig::start("media_player_ended", false).await;

    let before = rig.frames.count();
    rig.post("playlist", json!({ "files": [clip] })).await;
    rig.plays_to_the_end(before, "first playlist").await;

    // A playlist set after the end does not start by itself.
    let before = rig.frames.count();
    rig.post("playlist", json!({ "files": [clip] })).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        rig.frames.count(),
        before,
        "a playlist set after an ended clip started playing"
    );

    // A goto loads and plays as before.
    let before = rig.frames.count();
    rig.post("goto", json!({ "index": 0 })).await;
    assert_eq!(rig.player_state().await, "playing", "after goto");
    rig.plays_to_the_end(before, "after goto").await;

    // A seek back plays the file again.
    let before = rig.frames.count();
    rig.post("seek", json!({ "position_ns": 0 })).await;
    assert_eq!(rig.player_state().await, "playing", "after seek");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(rig.frames.count() > before, "nothing played after the seek");

    rig.stop_flow().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_looping_playlist_reads_playing_across_the_wrap() {
    gstreamer::init().unwrap();
    run_glib_main_loop();
    let dir = tempfile::tempdir().unwrap();
    let clip = write_h264_clip(dir.path(), "loop.mp4", CLIP_FRAMES);
    let rig = Rig::start("media_player_ended_loop", true).await;

    rig.post("playlist", json!({ "files": [clip] })).await;
    // Poll until well into the second time round.
    let deadline = Instant::now() + Duration::from_secs(20);
    while rig.frames.count() < CLIP_FRAMES as usize * 3 / 2 {
        assert_eq!(rig.player_state().await, "playing");
        assert!(
            Instant::now() < deadline,
            "only {} frames, the playlist did not wrap",
            rig.frames.count()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    rig.stop_flow().await;
}
