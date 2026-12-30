//! WHEP Player - serves web pages and static assets for playing WHEP streams.
//!
//! URL Structure:
//! - `/player/whep` - HTML page for playing a single WHEP stream
//! - `/player/whep-streams` - HTML page listing all active WHEP streams
//! - `/static/whep.css` - Shared CSS styles
//! - `/static/whep.js` - Shared JavaScript for WebRTC connections
//! - `/whep/{endpoint_id}` - Proxy to internal WHEP servers
//! - `/api/whep-streams` - JSON API listing all active WHEP endpoints

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
};
use serde::Deserialize;

use crate::assets::WhepAssets;
use crate::state::AppState;

// ============================================================================
// Player Pages (served from embedded HTML templates)
// ============================================================================

#[derive(Deserialize)]
pub struct WhepPlayerQuery {
    /// The WHEP endpoint URL to connect to (e.g., /whep/my-stream)
    endpoint: Option<String>,
}

/// Serve the WHEP player HTML page.
/// GET /player/whep?endpoint=/whep/my-stream
pub async fn whep_player(Query(params): Query<WhepPlayerQuery>) -> impl IntoResponse {
    let endpoint = params.endpoint.unwrap_or_default();

    match WhepAssets::get("player.html") {
        Some(content) => {
            // Convert to string and replace placeholder
            let html = String::from_utf8_lossy(&content.data);
            let html = html.replace("{{ENDPOINT}}", &endpoint);
            Html(html)
        }
        None => Html("<html><body>Player template not found</body></html>".to_string()),
    }
}

/// Serve the WHEP streams page HTML.
/// GET /player/whep-streams
pub async fn whep_streams_page() -> impl IntoResponse {
    match WhepAssets::get("streams.html") {
        Some(content) => {
            let html = String::from_utf8_lossy(&content.data);
            Html(html.to_string())
        }
        None => Html("<html><body>Streams template not found</body></html>".to_string()),
    }
}

// ============================================================================
// WHEP Proxy (endpoint_id-based routing via WhepRegistry)
// ============================================================================

/// Remove `level-id=<n>;` (or `level-id=<n>` if trailing) from any H.265
/// `a=fmtp` line in an SDP. webrtcsink advertises level-id=180 (level 6.0)
/// regardless of the actual stream level; Chrome desktop's HW HEVC decoder
/// rejects level 6.0 because most platforms cap out at level 5.1 / 5.2. With
/// no level-id present, browsers default to a level compatible with the
/// actual encoded SPS.
fn strip_h265_fmtp_level_id(sdp: &str) -> String {
    // First pass: figure out which PTs are H.265 via rtpmap.
    let mut h265_pts: std::collections::HashSet<String> = std::collections::HashSet::new();
    for line in sdp.lines() {
        if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            if let Some(sp) = rest.find(' ') {
                let pt = &rest[..sp];
                let codec = rest[sp + 1..].split('/').next().unwrap_or("");
                if codec.eq_ignore_ascii_case("H265") {
                    h265_pts.insert(pt.to_string());
                }
            }
        }
    }
    if h265_pts.is_empty() {
        return sdp.to_string();
    }

    let mut out = String::with_capacity(sdp.len());
    for line in sdp.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("a=fmtp:") {
            // Find the PT prefix of the fmtp line and check if it's H.265.
            if let Some(sp) = rest.find(' ') {
                let pt = &rest[..sp];
                if h265_pts.contains(pt) {
                    // Drop `level-id=<digits>` plus an optional trailing `;`.
                    let params = &rest[sp + 1..];
                    let cleaned = remove_fmtp_field(params, "level-id");
                    out.push_str("a=fmtp:");
                    out.push_str(pt);
                    out.push(' ');
                    out.push_str(&cleaned);
                    continue;
                }
            }
        }
        out.push_str(line);
    }
    out
}

/// Remove a `key=value` (with optional trailing `;`) from an fmtp parameter
/// string. Preserves line endings.
fn remove_fmtp_field(params: &str, key: &str) -> String {
    let needle = format!("{}=", key);
    let Some(idx) = params.find(&needle) else {
        return params.to_string();
    };
    // Find end of value (next `;` or end of relevant portion).
    let after = &params[idx + needle.len()..];
    let end_rel = after.find(';').map(|i| i + 1).unwrap_or(after.len());
    let removed_total_len = needle.len() + end_rel;
    let mut out = String::with_capacity(params.len());
    out.push_str(&params[..idx]);
    out.push_str(&params[idx + removed_total_len..]);
    // Clean up double `;;` or leading `;` artifacts left after removal.
    out.replace(";;", ";").trim_start_matches(';').to_string()
}

/// Decide whether an H.264 profile-level-id (6 hex chars: profile_idc + iop +
/// level_idc) is one that gst-plugin-webrtc's `compat_profiles()` accepts.
/// That function panics outright on anything outside H264_PROFILES_COMPAT:
/// constrained-baseline, baseline, main, high, high-10, high-4:2:2,
/// high-4:4:4. So we have to filter at the SDP layer.
fn is_supported_h264_profile_level_id(value: &str) -> bool {
    if value.len() < 6 {
        return false;
    }
    let Ok(profile_idc) = u8::from_str_radix(&value[0..2], 16) else {
        return false;
    };
    let Ok(profile_iop) = u8::from_str_radix(&value[2..4], 16) else {
        return false;
    };
    // Bits in profile_iop:
    //   0x80 constraint_set0_flag
    //   0x40 constraint_set1_flag
    //   0x20 constraint_set2_flag
    //   0x10 constraint_set3_flag  -> "*-intra" variants (not supported)
    //   0x08 constraint_set4_flag  -> "progressive-high" / "constrained-high"
    //   0x04 constraint_set5_flag  -> "progressive-high" / "constrained-high"
    let bad_high_constraints = (profile_iop & 0x1C) != 0;
    match profile_idc {
        66 => true,                      // baseline / constrained-baseline
        77 => (profile_iop & 0x10) == 0, // main (not main-intra)
        88 => false,                     // extended — not in webrtcsink whitelist
        100 => !bad_high_constraints,    // high (block constrained/progressive/intra)
        110 => !bad_high_constraints,    // high-10
        122 => !bad_high_constraints,    // high-4:2:2
        244 => !bad_high_constraints,    // high-4:4:4
        _ => false,                      // scalable, multiview, stereo, etc.
    }
}

/// Strip `a=fmtp:N profile-level-id=...` lines whose profile webrtcsink would
/// panic on. Leaving the rtpmap intact lets webrtcsink still accept the
/// payload type — it just won't have a profile constraint, so it picks its
/// internal default (baseline) instead of crashing the whole process.
fn filter_unsupported_h264_profiles(sdp: &str, endpoint_id: &str) -> String {
    let mut out = String::with_capacity(sdp.len());
    let mut removed_pts: Vec<String> = Vec::new();
    let mut all_pts: Vec<(String, String)> = Vec::new();
    for line in sdp.split_inclusive('\n') {
        // Only inspect a=fmtp lines that look like H.264 profile-level-id
        if !line.starts_with("a=fmtp:") {
            out.push_str(line);
            continue;
        }
        let Some(rest) = line.strip_prefix("a=fmtp:") else {
            out.push_str(line);
            continue;
        };
        let Some(sp) = rest.find(' ') else {
            out.push_str(line);
            continue;
        };
        let (pt, params) = rest.split_at(sp);
        if let Some(idx) = params.find("profile-level-id=") {
            let after = &params[idx + "profile-level-id=".len()..];
            let end = after
                .find(|c: char| c == ';' || c.is_whitespace())
                .unwrap_or(after.len());
            let pli = &after[..end];
            all_pts.push((pt.to_string(), pli.to_string()));
            if !is_supported_h264_profile_level_id(pli) {
                removed_pts.push(format!("{}={}", pt, pli));
                continue; // drop this line
            }
        }
        out.push_str(line);
    }
    if !removed_pts.is_empty() {
        tracing::info!(
            "WHEP offer for endpoint '{}': stripped {} unsupported H264 fmtp(s) {:?}; all H264 PTs in offer: {:?}",
            endpoint_id,
            removed_pts.len(),
            removed_pts,
            all_pts
        );
    } else {
        tracing::debug!(
            "WHEP offer for endpoint '{}': all H264 profile-level-ids supported: {:?}",
            endpoint_id,
            all_pts
        );
    }

    // Diagnostic: list ALL video codecs the browser offered (from a=rtpmap
    // lines). Useful for verifying whether H265/HEVC, VP8, VP9, AV1 are
    // present in the offer — separate from H264-specific filtering above.
    {
        let codecs: Vec<String> = sdp
            .lines()
            .filter_map(|l| {
                l.strip_prefix("a=rtpmap:").and_then(|rest| {
                    rest.find(' ').map(|sp| {
                        let (pt, codec) = rest.split_at(sp);
                        let codec = codec.trim();
                        format!("{}={}", pt, codec)
                    })
                })
            })
            .collect();
        tracing::debug!(
            "WHEP offer for endpoint '{}': all rtpmap codecs: {:?}",
            endpoint_id,
            codecs
        );
    }

    out
}

/// Proxy POST requests to /whep/{endpoint_id}
/// Looks up the internal port from WhepRegistry and forwards to localhost:{port}/whep/endpoint
#[utoipa::path(
    post,
    path = "/whep/{endpoint_id}",
    tag = "whep",
    params(
        ("endpoint_id" = String, Path, description = "WHEP endpoint identifier")
    ),
    responses(
        (status = 201, description = "WHEP session created, SDP answer returned", content_type = "application/sdp"),
        (status = 404, description = "WHEP endpoint not found"),
        (status = 502, description = "Proxy error forwarding to internal WHEP server")
    )
)]
pub async fn whep_endpoint_proxy(
    State(state): State<AppState>,
    Path(endpoint_id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    // Log the raw SDP offer the browser sent, then the SDP after our
    // profile-level-id filter, and finally the SDP answer from webrtcsink.
    // Lets us trace exactly what each side advertises.
    tracing::debug!(
        "WHEP SDP OFFER (raw) for '{}' [{} bytes]:\n{}",
        endpoint_id,
        body.len(),
        body
    );

    // Renumber low H.265 PTs (Chrome offers H265 on PT < 96, which
    // rtph265pay's src-pad template rejects → discovery link fails → codec
    // dropped → m=video goes inactive). Move them into [96, 127]; the answer
    // is mapped back below and WHEP Output sends the offered PT on the wire.
    let (body, pt_mapping) = super::whep_h265_pt::renumber_offer(&body, &endpoint_id);

    // Filter out H264 fmtp lines with profile-level-ids that webrtcsink's
    // compat_profiles() panics on (constrained-high, progressive-high,
    // extended, scalable-*, etc — anything outside H264_PROFILES_COMPAT in
    // gst-plugin-webrtc/src/utils.rs). Without this, mobile browsers (notably
    // Safari/iOS) that advertise profile-level-id=640c1f abort the whole
    // strom process.
    let body = filter_unsupported_h264_profiles(&body, &endpoint_id);

    tracing::debug!(
        "WHEP SDP OFFER (after strip) for '{}' [{} bytes]:\n{}",
        endpoint_id,
        body.len(),
        body
    );

    // Look up internal port from registry
    let port = match state.whep_registry().get_port(&endpoint_id).await {
        Some(p) => p,
        None => {
            // Not registered: the flow is stopped, never started, or the
            // block's endpoint_id was changed since the player loaded.
            //
            // debug!, not warn!: the WHEP router carries no auth middleware and
            // endpoint_id is a percent-decoded path segment, so anyone who can
            // reach the port would otherwise get a log line per request out of
            // us. {:?} escapes the value — a decoded newline could forge a line.
            tracing::debug!("WHEP offer for unregistered endpoint {:?}", endpoint_id);
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Body::from(format!(
                    "WHEP endpoint '{}' not found",
                    endpoint_id
                )))
                .unwrap();
        }
    };

    let target_url = format!("http://127.0.0.1:{}/whep/endpoint", port);
    let client = reqwest::Client::new();

    let mut request = client.post(&target_url);

    // Forward content-type header
    if let Some(content_type) = headers.get(header::CONTENT_TYPE) {
        if let Ok(ct) = content_type.to_str() {
            request = request.header(header::CONTENT_TYPE, ct);
        }
    }

    request = request.body(body);

    match request.send().await {
        Ok(response) => {
            let status = response.status();

            // Get Location header for resource URL and rewrite it
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());

            // Collect all Link headers (WHEP spec: ICE servers sent via Link headers)
            let link_headers: Vec<String> = response
                .headers()
                .get_all(header::LINK)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .map(|s| s.to_string())
                .collect();

            let body_bytes = response.bytes().await.unwrap_or_default();

            // DIAGNOSTIC: log the SDP answer webrtcsink returned (before our
            // post-processing).
            tracing::debug!(
                "WHEP SDP ANSWER (raw) for '{}' status={} [{} bytes]:\n{}",
                endpoint_id,
                status.as_u16(),
                body_bytes.len(),
                String::from_utf8_lossy(&body_bytes)
            );

            // Post-process the SDP answer: strip H.265 `level-id` from any
            // `a=fmtp` line. webrtcsink hardcodes level-id=180 (level 6.0)
            // which exceeds what most browser HW HEVC decoders support
            // (typically up to 5.1). With no level-id, browsers default to
            // a sane level that matches the actual stream the encoder emits.
            let body_bytes = if body_bytes.windows(5).any(|w| w == b"H265/") {
                let answer = String::from_utf8_lossy(&body_bytes).into_owned();
                let rewritten = strip_h265_fmtp_level_id(&answer);
                // Back to the payload types the browser offered.
                let rewritten = super::whep_h265_pt::restore_answer(&rewritten, &pt_mapping);
                if rewritten != answer {
                    tracing::debug!(
                        "WHEP SDP ANSWER (final) for '{}' [{} bytes]:\n{}",
                        endpoint_id,
                        rewritten.len(),
                        rewritten
                    );
                }
                rewritten.into_bytes().into()
            } else {
                body_bytes
            };

            let mut builder = Response::builder()
                .status(StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK))
                .header(header::CONTENT_TYPE, "application/sdp")
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .header(
                    header::ACCESS_CONTROL_ALLOW_METHODS,
                    "POST, DELETE, OPTIONS",
                )
                .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "Content-Type")
                .header(header::ACCESS_CONTROL_EXPOSE_HEADERS, "Location, Link");

            if let Some(loc) = location {
                // Rewrite location from /whep/resource/{id} to /whep/{endpoint_id}/resource/{id}
                let proxy_location = if loc.starts_with("/whep/resource/") {
                    let resource_id = loc.trim_start_matches("/whep/resource/");
                    format!("/whep/{}/resource/{}", endpoint_id, resource_id)
                } else {
                    format!("/whep/{}{}", endpoint_id, loc)
                };
                builder = builder.header(header::LOCATION, proxy_location);
            }

            // Relay all Link headers (for ICE server configuration per WHEP spec)
            for link in link_headers {
                builder = builder.header(header::LINK, link);
            }

            builder.body(Body::from(body_bytes)).unwrap()
        }
        Err(e) => {
            // The endpoint is in the registry but its whepserversink is not
            // answering on the registered port — most often because the flow's
            // pipeline never reached PLAYING, so the signaller never opened it.
            // Without this the client sees a bare 502 and the log says nothing.
            tracing::error!(
                "WHEP offer proxy to {} for endpoint '{}' failed: {}",
                target_url,
                endpoint_id,
                e
            );
            Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Body::from(format!("Proxy error: {}", e)))
                .unwrap()
        }
    }
}

/// Proxy DELETE requests to /whep/{endpoint_id}/resource/{resource_id}
#[utoipa::path(
    delete,
    path = "/whep/{endpoint_id}/resource/{resource_id}",
    tag = "whep",
    params(
        ("endpoint_id" = String, Path, description = "WHEP endpoint identifier"),
        ("resource_id" = String, Path, description = "WHEP resource/session identifier")
    ),
    responses(
        (status = 200, description = "WHEP session deleted"),
        (status = 404, description = "WHEP endpoint not found"),
        (status = 502, description = "Proxy error forwarding to internal WHEP server")
    )
)]
pub async fn whep_resource_proxy_delete(
    State(state): State<AppState>,
    Path((endpoint_id, resource_id)): Path<(String, String)>,
) -> Response {
    let port = match state.whep_registry().get_port(&endpoint_id).await {
        Some(p) => p,
        None => {
            // debug! and {:?} for the same reason as the offer path above:
            // unauthenticated route, attacker-supplied endpoint_id.
            tracing::debug!(
                "WHEP resource DELETE for unregistered endpoint {:?}",
                endpoint_id
            );
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Body::from(format!(
                    "WHEP endpoint '{}' not found",
                    endpoint_id
                )))
                .unwrap();
        }
    };

    let target_url = format!("http://127.0.0.1:{}/whep/resource/{}", port, resource_id);
    let client = reqwest::Client::new();

    match client.delete(&target_url).send().await {
        Ok(response) => {
            let status = response.status();
            Response::builder()
                .status(StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK))
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Body::empty())
                .unwrap()
        }
        Err(e) => {
            tracing::error!(
                "WHEP resource DELETE proxy to {} for endpoint '{}' failed: {}",
                target_url,
                endpoint_id,
                e
            );
            Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Body::from(format!("Proxy error: {}", e)))
                .unwrap()
        }
    }
}

/// Handle OPTIONS preflight for /whep/{endpoint_id}
#[utoipa::path(
    options,
    path = "/whep/{endpoint_id}",
    tag = "whep",
    params(
        ("endpoint_id" = String, Path, description = "WHEP endpoint identifier")
    ),
    responses(
        (status = 204, description = "CORS preflight response")
    )
)]
pub async fn whep_endpoint_proxy_options() -> Response {
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::ACCESS_CONTROL_ALLOW_METHODS, "POST, OPTIONS")
        .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "Content-Type")
        .header(header::ACCESS_CONTROL_MAX_AGE, "86400")
        .body(Body::empty())
        .unwrap()
}

/// Proxy PATCH requests to /whep/{endpoint_id}/resource/{resource_id} for ICE candidates
#[utoipa::path(
    patch,
    path = "/whep/{endpoint_id}/resource/{resource_id}",
    tag = "whep",
    params(
        ("endpoint_id" = String, Path, description = "WHEP endpoint identifier"),
        ("resource_id" = String, Path, description = "WHEP resource/session identifier")
    ),
    responses(
        (status = 204, description = "ICE candidates accepted"),
        (status = 404, description = "WHEP endpoint not found"),
        (status = 502, description = "Proxy error forwarding to internal WHEP server")
    )
)]
pub async fn whep_resource_proxy_patch(
    State(state): State<AppState>,
    Path((endpoint_id, resource_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let port = match state.whep_registry().get_port(&endpoint_id).await {
        Some(p) => p,
        None => {
            tracing::warn!(
                "WHEP trickle-ICE PATCH for unregistered endpoint '{}'",
                endpoint_id
            );
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Body::from(format!(
                    "WHEP endpoint '{}' not found",
                    endpoint_id
                )))
                .unwrap();
        }
    };

    let target_url = format!("http://127.0.0.1:{}/whep/resource/{}", port, resource_id);
    let client = reqwest::Client::new();

    let mut request = client.patch(&target_url);

    // Forward content-type header (typically application/trickle-ice-sdpfrag)
    if let Some(content_type) = headers.get(header::CONTENT_TYPE) {
        if let Ok(ct) = content_type.to_str() {
            request = request.header(header::CONTENT_TYPE, ct);
        }
    }

    request = request.body(body);

    match request.send().await {
        Ok(response) => {
            let status = response.status();
            Response::builder()
                .status(StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::NO_CONTENT))
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Body::empty())
                .unwrap()
        }
        Err(e) => {
            tracing::error!(
                "WHEP trickle-ICE PATCH proxy to {} for endpoint '{}' failed: {}",
                target_url,
                endpoint_id,
                e
            );
            Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Body::from(format!("Proxy error: {}", e)))
                .unwrap()
        }
    }
}

/// Handle OPTIONS preflight for /whep/{endpoint_id}/resource/{resource_id}
#[utoipa::path(
    options,
    path = "/whep/{endpoint_id}/resource/{resource_id}",
    tag = "whep",
    params(
        ("endpoint_id" = String, Path, description = "WHEP endpoint identifier"),
        ("resource_id" = String, Path, description = "WHEP resource/session identifier")
    ),
    responses(
        (status = 204, description = "CORS preflight response")
    )
)]
pub async fn whep_resource_proxy_options() -> Response {
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            "PATCH, DELETE, OPTIONS",
        )
        .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "Content-Type")
        .header(header::ACCESS_CONTROL_MAX_AGE, "86400")
        .body(Body::empty())
        .unwrap()
}

// ============================================================================
// WHEP Streams API (JSON)
// ============================================================================

pub use strom_types::whep::{IceServer, IceServersResponse, WhepStreamInfo, WhepStreamsResponse};

/// GET /api/whep-streams - List all active WHEP streams (JSON API).
#[utoipa::path(
    get,
    path = "/api/whep-streams",
    tag = "whep",
    responses(
        (status = 200, description = "List of active WHEP streams", body = WhepStreamsResponse)
    )
)]
pub async fn list_whep_streams(State(state): State<AppState>) -> axum::Json<WhepStreamsResponse> {
    let endpoints = state.whep_registry().list_all().await;

    let streams = endpoints
        .into_iter()
        .map(|(endpoint_id, entry)| WhepStreamInfo {
            endpoint_id,
            num_audio_tracks: entry.num_audio_tracks,
            num_video_tracks: entry.num_video_tracks,
        })
        .collect();

    axum::Json(WhepStreamsResponse { streams })
}

// ============================================================================
// ICE Servers API
// ============================================================================

/// Parse an ICE server URL into the browser-compatible format.
/// TURN URLs with embedded credentials (turn:user:pass@host:port) are parsed
/// into separate urls, username, and credential fields.
///
/// Handles both standard URI format (turn:user:pass@host) and
/// GStreamer format (turn://user:pass@host).
fn parse_ice_server(url: &str) -> IceServer {
    // Check if it's a TURN URL with credentials
    if url.starts_with("turn:") || url.starts_with("turns:") {
        // Determine scheme and strip optional // after scheme
        let (scheme, rest) = if let Some(rest) = url.strip_prefix("turns://") {
            ("turns:", rest)
        } else if let Some(rest) = url.strip_prefix("turn://") {
            ("turn:", rest)
        } else if let Some(rest) = url.strip_prefix("turns:") {
            ("turns:", rest)
        } else if let Some(rest) = url.strip_prefix("turn:") {
            ("turn:", rest)
        } else {
            // Shouldn't happen given the outer if, but be safe
            return IceServer {
                urls: url.to_string(),
                username: None,
                credential: None,
            };
        };

        if let Some(at_pos) = rest.rfind('@') {
            // Has credentials: user:pass@host:port
            let credentials = &rest[..at_pos];
            let host_port = &rest[at_pos + 1..];

            // Split credentials on first ':' (username:password)
            if let Some(colon_pos) = credentials.find(':') {
                let username = &credentials[..colon_pos];
                let password = &credentials[colon_pos + 1..];

                return IceServer {
                    urls: format!("{}{}", scheme, host_port),
                    username: Some(username.to_string()),
                    credential: Some(password.to_string()),
                };
            }
        }
    }

    // STUN server or TURN without embedded credentials
    // Normalize stun:// to stun: for browser compatibility
    let normalized_url = if let Some(rest) = url.strip_prefix("stun://") {
        format!("stun:{}", rest)
    } else if let Some(rest) = url.strip_prefix("turn://") {
        if !url.contains('@') {
            format!("turn:{}", rest)
        } else {
            url.to_string()
        }
    } else if let Some(rest) = url.strip_prefix("turns://") {
        if !url.contains('@') {
            format!("turns:{}", rest)
        } else {
            url.to_string()
        }
    } else {
        url.to_string()
    };

    IceServer {
        urls: normalized_url,
        username: None,
        credential: None,
    }
}

/// GET /api/ice-servers - Get configured ICE servers for WebRTC connections.
#[utoipa::path(
    get,
    path = "/api/ice-servers",
    tag = "whep",
    responses(
        (status = 200, description = "List of configured ICE servers", body = IceServersResponse)
    )
)]
pub async fn get_ice_servers(State(state): State<AppState>) -> axum::Json<IceServersResponse> {
    let turn_auth = state.turn_auth();
    let now = std::time::SystemTime::now();
    let ice_servers = state
        .ice_servers()
        .iter()
        .map(|url| {
            turn_auth
                .as_ref()
                .and_then(|auth| auth.client_ice_server(url, now))
                .unwrap_or_else(|| parse_ice_server(url))
        })
        .collect();

    axum::Json(IceServersResponse {
        ice_servers,
        ice_transport_policy: state.ice_transport_policy().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_stun_server() {
        let server = parse_ice_server("stun:stun.l.google.com:19302");
        assert_eq!(server.urls, "stun:stun.l.google.com:19302");
        assert!(server.username.is_none());
        assert!(server.credential.is_none());
    }

    #[test]
    fn test_parse_turn_server_with_credentials() {
        let server = parse_ice_server("turn:myuser:mypassword@turn.example.com:3478");
        assert_eq!(server.urls, "turn:turn.example.com:3478");
        assert_eq!(server.username, Some("myuser".to_string()));
        assert_eq!(server.credential, Some("mypassword".to_string()));
    }

    #[test]
    fn test_parse_turns_server_with_credentials() {
        let server = parse_ice_server("turns:user:pass@turn.example.com:5349");
        assert_eq!(server.urls, "turns:turn.example.com:5349");
        assert_eq!(server.username, Some("user".to_string()));
        assert_eq!(server.credential, Some("pass".to_string()));
    }

    #[test]
    fn test_parse_turn_server_without_credentials() {
        let server = parse_ice_server("turn:turn.example.com:3478");
        assert_eq!(server.urls, "turn:turn.example.com:3478");
        assert!(server.username.is_none());
        assert!(server.credential.is_none());
    }

    // Tests for GStreamer-style URLs with ://

    #[test]
    fn test_parse_stun_server_with_slashes() {
        let server = parse_ice_server("stun://stun.l.google.com:19302");
        assert_eq!(server.urls, "stun:stun.l.google.com:19302");
        assert!(server.username.is_none());
        assert!(server.credential.is_none());
    }

    #[test]
    fn test_parse_turn_server_with_slashes_and_credentials() {
        let server = parse_ice_server("turn://myuser:mypassword@turn.example.com:3478");
        assert_eq!(server.urls, "turn:turn.example.com:3478");
        assert_eq!(server.username, Some("myuser".to_string()));
        assert_eq!(server.credential, Some("mypassword".to_string()));
    }

    #[test]
    fn test_parse_turns_server_with_slashes_and_credentials() {
        let server = parse_ice_server("turns://user:pass@turn.example.com:5349");
        assert_eq!(server.urls, "turns:turn.example.com:5349");
        assert_eq!(server.username, Some("user".to_string()));
        assert_eq!(server.credential, Some("pass".to_string()));
    }

    #[test]
    fn test_parse_turn_server_with_slashes_without_credentials() {
        let server = parse_ice_server("turn://turn.example.com:3478");
        assert_eq!(server.urls, "turn:turn.example.com:3478");
        assert!(server.username.is_none());
        assert!(server.credential.is_none());
    }
}
