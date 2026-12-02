//! The Strip Switcher's strip layout API.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use strom_types::api::StripLayout;
use strom_types::FlowId;

use crate::blocks::builtin::strip_switcher::{Settings, BLOCK_ID};
use crate::state::AppState;

/// Get the strip layout of a Strip Switcher block: the strip's size and each
/// input's tile, for a page that maps a click on the strip to an input.
#[utoipa::path(
    get,
    path = "/api/flows/{flow_id}/blocks/{block_id}/strip-layout",
    params(
        ("flow_id" = String, Path, description = "Flow ID (UUID)"),
        ("block_id" = String, Path, description = "Strip Switcher block ID"),
    ),
    responses(
        (status = 200, description = "The strip's canvas and tiles", body = StripLayout),
        (status = 400, description = "The block's settings do not make a valid strip"),
        (status = 404, description = "Flow not found, or the block is not a Strip Switcher"),
    ),
    tag = "blocks"
)]
pub async fn get_strip_layout(
    State(state): State<AppState>,
    Path((flow_id, block_id)): Path<(FlowId, String)>,
) -> Result<Json<StripLayout>, StatusCode> {
    let flows = state.get_flows().await;
    let flow = flows
        .iter()
        .find(|f| f.id == flow_id)
        .ok_or(StatusCode::NOT_FOUND)?;
    let block = flow
        .blocks
        .iter()
        .find(|b| b.id == block_id && b.block_definition_id == BLOCK_ID)
        .ok_or(StatusCode::NOT_FOUND)?;
    Settings::parse(&block.properties)
        .layout()
        .map(Json)
        .map_err(|_| StatusCode::BAD_REQUEST)
}
