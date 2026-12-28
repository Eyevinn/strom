//! `GET /api/system/threads` end to end (#1389): CPU use of every thread in the
//! process by name, plus the process total.

use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use strom::auth::AuthConfig;
use strom::create_app_with_state_and_auth;
use strom::state::AppState;
use strom::storage::JsonFileStorage;
use strom_types::ProcessThreadStats;
use tempfile::TempDir;
use tower::ServiceExt;

fn new_state(dir: &TempDir) -> AppState {
    AppState::new(
        JsonFileStorage::new(dir.path().join("flows.json")),
        dir.path().join("blocks.json"),
        dir.path(),
        vec![],
        "all".to_string(),
        vec![],
        false,
        false,
    )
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

async fn get_threads(app: &Router) -> ProcessThreadStats {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/system/threads")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).expect("body must be a ProcessThreadStats")
}

/// A thread that is not a GStreamer streaming thread, so the registry has
/// never heard of it, shows up by name with CPU use, and the process total is
/// at least the sum of the listed threads.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn lists_a_busy_thread_by_name_and_process_total_covers_the_sum() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    // 15 characters: the most Linux keeps of a thread name.
    const NAME: &str = "strom-burn-1389";

    gstreamer::init().unwrap();
    let dir = TempDir::new().unwrap();
    let app = app(&new_state(&dir)).await;

    let stop = Arc::new(AtomicBool::new(false));
    let burner = {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name(NAME.to_string())
            .spawn(move || {
                let mut x = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    x = std::hint::black_box(x.wrapping_add(1));
                }
                x
            })
            .unwrap()
    };

    // The first request takes the baseline and waits one window, with the
    // burner running the whole time.
    let stats = get_threads(&app).await;
    stop.store(true, Ordering::Relaxed);
    burner.join().unwrap();

    assert!(stats.per_thread_available);
    assert!(stats.window_ms >= 1000, "window was {} ms", stats.window_ms);
    let burn = stats
        .threads
        .iter()
        .find(|t| t.name == NAME)
        .unwrap_or_else(|| panic!("thread {NAME} not listed in {:?}", stats.threads));
    assert!(burn.cpu_usage > 0.0, "cpu_usage was {}", burn.cpu_usage);
    assert!(burn.element_name.is_none() && burn.flow_id.is_none());

    let listed: f32 = stats.threads.iter().map(|t| t.cpu_usage).sum();
    assert!(
        stats.process_cpu_usage + 0.01 >= listed,
        "process total {} is below the sum of threads {}",
        stats.process_cpu_usage,
        listed
    );
}

/// Where per-thread numbers are not built, the response says so instead of
/// returning an empty list that reads as "no threads".
#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn says_per_thread_is_unavailable() {
    gstreamer::init().unwrap();
    let dir = TempDir::new().unwrap();
    let app = app(&new_state(&dir)).await;

    let stats = get_threads(&app).await;
    assert!(!stats.per_thread_available);
    assert!(stats.threads.is_empty());
}
