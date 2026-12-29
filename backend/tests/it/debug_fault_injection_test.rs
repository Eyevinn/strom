//! The fault injection route (#1570): refused by default, and with it on, a
//! fault in one flow's element leaves another flow running.
//!
//! The route is a testing aid for containment checks on a beta instance. It is
//! switched on at startup (`STROM_DEBUG_FAULT_INJECTION`), which a test does
//! with `AppState::set_fault_injection`, the call `main` makes.
//!
//! Both tests call the real route through the router. Without the feature the
//! route does not exist: the first test then gets the generic "not found" body
//! instead of the refusal that names the setting, and the second gets a 404
//! where it expects 200, so both fail.

use crate::common;

use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use strom::auth::AuthConfig;
use strom::create_app_with_state_and_auth;
use strom::state::AppState;
use strom_types::api::ErrorResponse;
use strom_types::{Flow, FlowId, Link, PipelineState, PropertyValue, StromEvent};
use tower::ServiceExt;

const DEADLINE: Duration = Duration::from_secs(15);

/// Run the default GLib main context, where the pipelines' bus watches are
/// dispatched, as Strom does in production.
fn run_glib_main_loop() {
    std::thread::spawn(|| {
        let main_loop = gst::glib::MainLoop::new(None, false);
        main_loop.run();
    });
}

async fn app(state: &AppState) -> Router {
    // Explicitly unauthenticated, so a STROM_API_KEY in the developer's shell
    // cannot turn the assertions into a 401.
    let auth = AuthConfig {
        admin_user: None,
        admin_password_hash: None,
        api_key: None,
        native_gui_token: None,
        enabled: false,
        session_key: strom::auth::SessionKey::random(),
        session_cookie_secure: false,
    };
    create_app_with_state_and_auth(state.clone(), auth).await
}

/// A live `audiotestsrc` into a `fakesink`, element ids `src` and `sink`.
fn flow(name: &str) -> Flow {
    let mut flow = Flow::new(name);
    flow.elements.push(strom_types::Element {
        id: "src".to_string(),
        element_type: "audiotestsrc".to_string(),
        properties: HashMap::from([("is-live".to_string(), PropertyValue::Bool(true))]),
        position: [100.0, 200.0].into(),
        pad_properties: HashMap::new(),
    });
    flow.elements.push(strom_types::Element {
        id: "sink".to_string(),
        element_type: "fakesink".to_string(),
        properties: HashMap::from([
            ("sync".to_string(), PropertyValue::Bool(false)),
            ("async".to_string(), PropertyValue::Bool(false)),
        ]),
        position: [300.0, 200.0].into(),
        pad_properties: HashMap::new(),
    });
    flow.links.push(Link {
        from: "src:src".to_string(),
        to: "sink:sink".to_string(),
    });
    flow
}

async fn inject(app: &Router, flow_id: FlowId, element_id: &str) -> (StatusCode, Vec<u8>) {
    inject_with(app, flow_id, element_id, None).await
}

/// As `inject`, with an optional `Authorization: Bearer` token.
async fn inject_with(
    app: &Router,
    flow_id: FlowId,
    element_id: &str,
    bearer: Option<&str>,
) -> (StatusCode, Vec<u8>) {
    let body = serde_json::json!({
        "element_id": element_id,
        "mode": "error",
        "message": "injected by the test",
    });
    let mut request = Request::builder()
        .method("POST")
        .uri(format!("/api/flows/{flow_id}/debug/fault"))
        .header("content-type", "application/json");
    if let Some(token) = bearer {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = tokio::time::timeout(
        DEADLINE,
        app.clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap()),
    )
    .await
    .expect("the fault route did not answer in time")
    .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, bytes.to_vec())
}

/// PTS of the last buffer the flow's `sink` took, if it took one.
async fn last_pts(state: &AppState, flow_id: FlowId) -> Option<gst::ClockTime> {
    let pipelines = state.pipelines_read().await;
    let sink = pipelines.get(&flow_id)?.find_gst_element("sink")?;
    let sample = sink.property::<Option<gst::Sample>>("last-sample")?;
    sample.buffer()?.pts()
}

async fn flow_state(state: &AppState, flow_id: FlowId) -> Option<PipelineState> {
    let pipelines = state.pipelines_read().await;
    pipelines.get(&flow_id).map(|m| m.get_state())
}

/// Wait until the flow's sink has taken a buffer later than `after`.
async fn wait_for_newer_buffer(
    state: &AppState,
    flow_id: FlowId,
    after: Option<gst::ClockTime>,
    what: &str,
) -> gst::ClockTime {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(pts) = last_pts(state, flow_id).await {
            if after.is_none_or(|a| pts > a) {
                return pts;
            }
        }
        assert!(Instant::now() < deadline, "no new buffer: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// With the default settings the route is refused, and the refusal names the
/// setting: a build without the route answers with the generic not-found body.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_route_is_refused_by_default() {
    gst::init().unwrap();
    run_glib_main_loop();
    let state = common::state::new();
    let app = app(&state.app()).await;

    let a = flow("fault_default_refused");
    let flow_id = a.id;
    state.upsert_flow(a).await.expect("upsert_flow failed");
    tokio::time::timeout(DEADLINE, state.start_flow(&flow_id))
        .await
        .expect("start_flow timed out")
        .expect("start_flow failed");

    let (status, body) = inject(&app, flow_id, "sink").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let error: ErrorResponse = serde_json::from_slice(&body).expect("an ErrorResponse body");
    assert!(
        error.error.contains("STROM_DEBUG_FAULT_INJECTION"),
        "the refusal should name the setting, got {:?}",
        error.error
    );

    // Nothing was injected: the flow reports no error.
    assert_eq!(
        flow_state(&state, flow_id).await,
        Some(PipelineState::Playing)
    );
    let _ = state.stop_flow(&flow_id).await;
}

/// With it on, an error injected into flow A is reported for A, and flow B
/// stays PLAYING with buffers still flowing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_in_one_flow_leaves_the_other_flow_running() {
    gst::init().unwrap();
    run_glib_main_loop();
    let state = common::state::new();
    state.set_fault_injection(true);
    let app = app(&state.app()).await;
    let mut events = state.events().subscribe();

    let a = flow("fault_flow_a");
    let b = flow("fault_flow_b");
    let (a_id, b_id) = (a.id, b.id);
    for f in [a, b] {
        state.upsert_flow(f).await.expect("upsert_flow failed");
    }
    for id in [a_id, b_id] {
        tokio::time::timeout(DEADLINE, state.start_flow(&id))
            .await
            .expect("start_flow timed out")
            .expect("start_flow failed");
    }

    let b_before = wait_for_newer_buffer(&state, b_id, None, "flow B before the fault").await;

    // An element that is not there, and a flow that is not running.
    let (status, _) = inject(&app, a_id, "no-such-element").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = inject(&app, FlowId::from(uuid::Uuid::new_v4()), "sink").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = inject(&app, a_id, "sink").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "body: {}",
        String::from_utf8_lossy(&body)
    );

    // Flow A reports the error, with the text the test sent.
    tokio::time::timeout(DEADLINE, async {
        loop {
            match events.recv().await {
                Ok(StromEvent::PipelineError { flow_id, error, .. }) if flow_id == a_id => {
                    assert!(error.contains("injected by the test"), "error: {error}");
                    break;
                }
                Ok(StromEvent::PipelineError { flow_id, error, .. }) if flow_id == b_id => {
                    panic!("flow B reported an error: {error}");
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event channel failed: {e}"),
            }
        }
    })
    .await
    .expect("flow A never reported the injected error");

    // Flow B is still PLAYING and still takes buffers after the fault.
    assert_eq!(
        flow_state(&state, b_id).await,
        Some(PipelineState::Playing),
        "flow B left PLAYING after a fault in flow A"
    );
    wait_for_newer_buffer(&state, b_id, Some(b_before), "flow B after the fault in A").await;

    for id in [a_id, b_id] {
        let _ = state.stop_flow(&id).await;
    }
}

/// The route is behind authentication. With auth on and the feature on, a call
/// without credentials gets 401, and one with the API key reaches the handler
/// (here a 404 for a flow that is not there). This fails if the route moves to
/// the public router.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_route_needs_credentials_when_auth_is_on() {
    gst::init().unwrap();
    let state = common::state::new();
    state.set_fault_injection(true);
    let auth = AuthConfig {
        admin_user: None,
        admin_password_hash: None,
        api_key: Some("test-api-key".to_string()),
        native_gui_token: None,
        enabled: true,
        session_key: strom::auth::SessionKey::random(),
        session_cookie_secure: false,
    };
    let app = create_app_with_state_and_auth(state.app(), auth).await;
    let flow_id = FlowId::from(uuid::Uuid::new_v4());

    let (status, _) = inject_with(&app, flow_id, "sink", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no credentials");

    let (status, _) = inject_with(&app, flow_id, "sink", Some("wrong-key")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "wrong key");

    let (status, _) = inject_with(&app, flow_id, "sink", Some("test-api-key")).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a valid key should reach the handler"
    );
}
