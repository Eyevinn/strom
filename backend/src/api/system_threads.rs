//! CPU use of every thread in the Strom process.

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use strom_types::ProcessThreadStats;

use crate::state::AppState;

/// Get CPU use of the Strom process and of every thread in it
///
/// Returns the CPU use of the whole process and one entry per OS thread, with
/// its thread id, name and CPU use. A thread that is also a GStreamer streaming
/// thread in the thread registry carries its element, flow and block. CPU use
/// is a percentage where 100 is one fully used core, averaged over
/// `window_ms` (at least one second).
///
/// The first request after start takes about a second, because there is no
/// earlier sample to measure against. After that, requests answer at once and
/// get a new sample at most once per second.
///
/// Per-thread numbers are built for Linux. On other platforms only the process
/// total is reported, `per_thread_available` is false and `threads` is empty.
#[utoipa::path(
    get,
    path = "/api/system/threads",
    tag = "System",
    responses(
        (status = 200, description = "CPU use of the process and its threads", body = ProcessThreadStats),
        (status = 500, description = "The process CPU use could not be read")
    )
)]
pub async fn get_system_threads(
    State(state): State<AppState>,
) -> Result<Json<ProcessThreadStats>, StatusCode> {
    match state.get_process_thread_stats().await {
        Some(stats) => Ok(Json(stats)),
        None => {
            tracing::warn!("Failed to read process thread CPU use");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}
