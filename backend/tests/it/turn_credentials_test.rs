//! Time-limited TURN credentials (#1256): what `GET /api/ice-servers` hands
//! out with and without a secret, and what Strom's own pipelines get.

use crate::common;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};
use strom::auth::AuthConfig;
use strom::blocks::BlockBuildContext;
use strom::create_app_with_state_and_auth;
use strom::state::AppState;
use strom::storage::JsonFileStorage;
use strom::turn_credentials::TurnAuth;
use strom_types::block::{BlockInstance, Position};
use strom_types::{Flow, PropertyValue};
use tempfile::TempDir;
use tower::ServiceExt;

const SECRET: &str = "shared-turn-secret";

fn new_state(dir: &TempDir) -> AppState {
    AppState::new(
        JsonFileStorage::new(dir.path().join("flows.json")),
        dir.path().join("blocks.json"),
        dir.path(),
        vec![
            "stun:stun.example.com:3478".to_string(),
            "turn:alice:static@turn.example.com:3478".to_string(),
            "turn:minted.example.com:3478".to_string(),
        ],
        "all".to_string(),
        vec![],
        false,
        false,
    )
}

async fn get_ice_servers(state: &AppState) -> String {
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
    let response = create_app_with_state_and_auth(state.clone(), auth)
        .await
        .oneshot(
            Request::builder()
                .uri("/api/ice-servers")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test]
async fn without_a_secret_the_list_is_returned_as_configured() {
    gstreamer::init().unwrap();
    let dir = TempDir::new().unwrap();
    let body = get_ice_servers(&new_state(&dir)).await;
    let value: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        value,
        json!({
            "ice_servers": [
                { "urls": "stun:stun.example.com:3478" },
                {
                    "urls": "turn:turn.example.com:3478",
                    "username": "alice",
                    "credential": "static"
                },
                { "urls": "turn:minted.example.com:3478" }
            ],
            "ice_transport_policy": "all"
        })
    );
}

#[tokio::test]
async fn with_a_secret_each_call_mints_a_fresh_credential() {
    gstreamer::init().unwrap();
    let dir = TempDir::new().unwrap();
    let state = new_state(&dir);
    state.set_turn_auth(TurnAuth::from_settings(Some(SECRET), 600, 86_400));

    let before = unix_now();
    let first = get_ice_servers(&state).await;
    let second = get_ice_servers(&state).await;
    let after = unix_now();

    let mut usernames = Vec::new();
    for body in [first, second] {
        assert!(!body.contains(SECRET), "the secret is in the response");
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["ice_servers"][1]["username"], "alice");
        assert_eq!(value["ice_servers"][1]["credential"], "static");

        let minted = &value["ice_servers"][2];
        assert_eq!(minted["urls"], "turn:minted.example.com:3478");
        assert!(minted["credential"].is_string());
        let username = minted["username"].as_str().expect("username").to_string();
        let (expiry, _) = username.split_once(':').expect("expiry:id");
        let expiry: u64 = expiry.parse().unwrap();
        assert!((before + 600..=after + 600).contains(&expiry), "{expiry}");
        usernames.push(username);
    }
    assert_ne!(usernames[0], usernames[1]);
}

/// The list a flow is built with, as a block reads it through `turn_server()`.
#[tokio::test]
async fn pipelines_get_a_credential_with_the_server_lifetime() {
    gstreamer::init().unwrap();
    let dir = TempDir::new().unwrap();
    let state = AppState::new(
        JsonFileStorage::new(dir.path().join("flows.json")),
        dir.path().join("blocks.json"),
        dir.path(),
        vec!["turn:minted.example.com:3478".to_string()],
        "all".to_string(),
        vec![],
        false,
        false,
    );
    let turn_server = |state: &AppState| {
        BlockBuildContext::new(state.pipeline_ice_servers(), "all".to_string())
            .turn_server()
            .expect("a TURN server")
    };
    assert_eq!(turn_server(&state), "turn://minted.example.com:3478");

    state.set_turn_auth(TurnAuth::from_settings(Some(SECRET), 600, 86_400));
    let before = unix_now();
    let url = turn_server(&state);
    let after = unix_now();

    let userinfo = url
        .strip_prefix("turn://")
        .and_then(|rest| rest.strip_suffix("@minted.example.com:3478"))
        .expect("turn://user:password@host");
    let (user, _) = userinfo.split_once(':').expect("user:password");
    let (expiry, _) = user.split_once("%3A").expect("expiry%3Aid");
    let expiry: u64 = expiry.parse().unwrap();
    assert!((before + 86_400..=after + 86_400).contains(&expiry));
}

/// A started flow is built with minted credentials: the TURN URL a WHIP Input
/// endpoint hands each publisher session's `webrtcbin`. Fails if flow start
/// passes the configured list on as it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_started_flow_gets_a_minted_turn_credential() {
    gstreamer::init().unwrap();
    common::init_static_plugins();
    // What the block's ICE check and its slot chains need.
    if !common::plugins_available(&["nicesrc", "nicesink", "appsrc", "decodebin", "tee"]) {
        return;
    }
    let dir = TempDir::new().unwrap();
    let state = AppState::new(
        JsonFileStorage::new(dir.path().join("flows.json")),
        dir.path().join("blocks.json"),
        dir.path(),
        vec!["turn:minted.example.com:3478".to_string()],
        "all".to_string(),
        vec![],
        false,
        false,
    );
    state.set_turn_auth(TurnAuth::from_settings(Some(SECRET), 600, 86_400));

    let endpoint_id = "turn-credential";
    let mut flow = Flow::new("turn_credential");
    flow.blocks.push(BlockInstance {
        id: "whip".to_string(),
        block_definition_id: "builtin.whip_input".to_string(),
        name: None,
        properties: HashMap::from([
            (
                "endpoint_id".to_string(),
                PropertyValue::String(endpoint_id.to_string()),
            ),
            (
                "mode".to_string(),
                PropertyValue::String("video".to_string()),
            ),
        ]),
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert_flow");

    let before = unix_now();
    state.start_flow(&flow_id).await.expect("start_flow");
    let after = unix_now();
    let url = state
        .whip_session_manager()
        .get_endpoint_config(endpoint_id)
        .expect("start_flow registers the endpoint")
        .turn_server
        .clone()
        .expect("a TURN server");
    state.stop_flow(&flow_id).await.expect("stop_flow");

    let userinfo = url
        .strip_prefix("turn://")
        .and_then(|rest| rest.strip_suffix("@minted.example.com:3478"))
        .expect("turn://user:password@host");
    let (user, _) = userinfo.split_once(':').expect("user:password");
    let (expiry, _) = user.split_once("%3A").expect("expiry%3Aid");
    let expiry: u64 = expiry.parse().unwrap();
    assert!((before + 86_400..=after + 86_400).contains(&expiry));
}
