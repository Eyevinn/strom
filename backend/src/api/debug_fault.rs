//! Fault injection: make a named element of a running flow fail.
//!
//! Testing only. The route is refused unless the instance was started with
//! `STROM_DEBUG_FAULT_INJECTION=true` (or `[debug] fault_injection = true`).
//! It exists so a containment check can be run on a beta instance: fail one
//! element and see that other flows go on.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use gstreamer as gst;
use gstreamer::prelude::*;
use strom_types::api::{ErrorResponse, FaultMode, InjectFaultRequest, InjectFaultResponse};
use strom_types::FlowId;
use tracing::warn;

use crate::state::AppState;

/// Make an element of a running flow fail (testing only).
///
/// Refused with 404 unless fault injection is switched on at startup, so a
/// default instance answers as if the route did not exist.
#[utoipa::path(
    post,
    path = "/api/flows/{id}/debug/fault",
    params(("id" = String, Path, description = "Flow ID")),
    request_body = InjectFaultRequest,
    responses(
        (status = 200, description = "Fault injected", body = InjectFaultResponse),
        (status = 404, description = "Fault injection is not enabled, or the flow is not running, or it has no such element"),
        (status = 400, description = "Invalid flow ID"),
    ),
    tag = "debug"
)]
pub async fn inject_fault(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<InjectFaultRequest>,
) -> impl IntoResponse {
    if !state.fault_injection_enabled() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!(ErrorResponse::new(
                "Fault injection is not enabled (set STROM_DEBUG_FAULT_INJECTION=true at startup; testing only)"
            ))),
        )
            .into_response();
    }

    let flow_id: FlowId = match id.parse::<uuid::Uuid>() {
        Ok(uuid) => FlowId::from(uuid),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!(ErrorResponse::new("Invalid flow ID"))),
            )
                .into_response();
        }
    };

    let pipelines = state.pipelines_read().await;
    let Some(manager) = pipelines.get(&flow_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!(ErrorResponse::new(
                "Flow not found or not running"
            ))),
        )
            .into_response();
    };
    let Some(element) = manager.find_gst_element(&req.element_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!(ErrorResponse::new(format!(
                "Element '{}' not found in flow",
                req.element_id
            )))),
        )
            .into_response();
    };

    match req.mode {
        FaultMode::Error => {
            let text = req.message.as_deref().unwrap_or("injected fault");
            warn!(
                "Fault injection: posting an error from element '{}' in flow {}",
                req.element_id, flow_id
            );
            let message = gst::message::Error::builder(gst::CoreError::Failed, text)
                .src(element)
                .build();
            if element.post_message(message).is_err() {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!(ErrorResponse::new(
                        "The element has no bus to post the error on"
                    ))),
                )
                    .into_response();
            }
        }
    }

    Json(InjectFaultResponse {
        element_id: req.element_id,
        mode: req.mode,
    })
    .into_response()
}
