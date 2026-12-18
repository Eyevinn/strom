//! `/health` stays a liveness answer and the GPU session state is served by
//! `GET /api/version` (#1335, ADR-021). A change that makes `/health` depend
//! on GPU state, or drops the field from the system info, fails here.

use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use strom::state::AppState;
use tempfile::TempDir;
use tower::ServiceExt;

async fn get(app: &Router, uri: &str) -> (StatusCode, String) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn app(dir: &TempDir) -> Router {
    gstreamer::init().unwrap();
    let state = AppState::with_json_storage(
        dir.path().join("flows.json"),
        dir.path().join("blocks.json"),
        dir.path().join("media"),
        vec![],
        "all".to_string(),
        vec![],
        false,
        false,
    );
    strom::create_app_with_state(state).await
}

#[tokio::test]
async fn health_is_ok_and_the_system_info_carries_the_gpu_session() {
    let dir = TempDir::new().unwrap();
    let app = app(&dir).await;

    let (status, body) = get(&app, "/health").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "OK");

    let (status, body) = get(&app, "/api/version").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    let state = json["gpu_session"]["state"]
        .as_str()
        .expect("gpu_session.state is served");
    if strom::gpu::has_nvcodec_registered() {
        assert!(["ok", "failed"].contains(&state), "state was {state}");
    } else {
        // A host without a GPU is not a fault.
        assert_eq!(state, "no_gpu");
    }

    // Still liveness after reading the state.
    let (status, body) = get(&app, "/health").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "OK"));
}
