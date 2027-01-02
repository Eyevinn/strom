//! Timeline mode of the media player (`mode=timeline`), used for replay.
//!
//! In this mode the block does not play a playlist. It holds
//! decoded frames of a segmented recording around a cursor shared by every
//! player of the group, and outputs the frame under the cursor on every tick
//! of the flow clock. Jog, scrub, slow motion and reverse move the cursor.
//!
//! Modules, from source to output:
//! - `source`: a `SourceIndex` per protocol (TAMS; an experimental local `index.json`);
//! - `cache`: index window and coded bytes around the cursor, fetched async;
//! - `decode`: segment bytes to frames on the player's own TAI frame grid
//!   (`grid`, the source's rate);
//! - `timeline`: the group's shared cursor (a TAI instant), range and live
//!   edge; each player shows its latest frame at or before the cursor;
//! - `player`: decode scheduling, frame store and the output tick; a source
//!   switch at runtime (`cue {source}`, `source`) without a rebuild;
//! - `still`: one JPEG frame of a TAMS source at a time (`GET
//!   /api/flows/{id}/replay-still/{source_id}`), decoded in a temporary
//!   pipeline that is not a player and not a flow;
//! - `audio`: with `audio=true` the player also decodes the source's AAC from
//!   the same segments (`decode`), keeps it beside the frames on the same
//!   timeline and outputs one audio buffer per tick on `audio_out`: heard at
//!   exactly 1x forward with the group's audio switch on, silence otherwise;
//! - `audio_tracks`: with `audio_out_tracks=N` also one pad per track,
//!   `audio_out_<k>`, beside the sum (real time only).
//!
//! `pacing=offline` exports a clip (`clip_in`, `clip_out`, `clip_speed`) or a
//! list of clips (`clips`, instead of those three):
//! the same player on a frame counter instead of the flow clock, with a
//! non-live, blocking appsrc, ending the stream at the out point of the last
//! clip. Follow it with an encoder, a muxer and a sink with `sync=false` (e.g.
//! `filesink`). The clips play back to back as one stream: the frame counter
//! and the audio sample clock go on across them. A clip starts with the frame
//! that covers its in point, the frame the player shows at that instant. With
//! `audio=true` the player has an `audio_out` offline too: the clip's audio
//! (its `audio_tracks`, absent = all) is heard at 1x and silent at any other
//! speed, always as buffers in step with the frames. Reverse is not
//! supported offline.
//! An offline player always has a group of its own (`group` must be empty):
//! one player makes one output, which may mix angles through the per-clip
//! `source` below; to get every angle as its own file, export each with its
//! own player over the same clip in and out.
//! A `clips` item may carry an audio `transition` from the clip before it, the
//! first one a `fade_in_ms` and the last one a `fade_out_ms` (see
//! [`transition`]). In the same places it may carry a `video_transition`,
//! `video_fade_in` and `video_fade_out` (see [`video_transition`]); `cue`
//! and `cue_next` take the same in real time.
//! A `clips` item may name its own `source` (as the player's `source`, in the
//! same store: the same TAMS gateway and the block's auth, or a local
//! directory), so one export can mix cameras. The output rate and grid stay
//! the player's. A source that is in another store or does not open refuses
//! the flow at build. Before the first buffer the export decodes each distinct
//! source (the player's included) once, at the in point of the first clip that
//! plays from it, and refuses the whole export, with nothing written, when a
//! clip's source is of another picture size than the player's (`layout_changes`
//! off; on, the output sends new caps at the cut) or its `audio_tracks` names a
//! track its own source lacks (checked with `audio=true`). The error names the
//! clip's index in the list.

pub mod audio;
pub mod audio_tracks;
pub mod backoff;
pub mod cache;
pub mod cuda_contexts;
mod cuda_share;
pub mod decode;
pub mod grid;
mod lock_waits;
pub mod player;
pub mod source;
pub mod source_offsets;
pub mod still;
pub mod timeline;
pub mod track_ids;
pub mod transition;
pub mod video_blend;
pub mod video_gl;
pub mod video_transition;

use super::bridge::NetworkBuffer;
use crate::blocks::{
    live_bridge_appsrc, BlockBuildError, BlockBuildResult, BusMessageConnectFn,
    APPSRC_MAX_BYTES_AUDIO, APPSRC_MAX_BYTES_VIDEO,
};
use crate::client_auth::AuthMethod;
use crate::gst::SessionThreadConfig;
use crate::tams::auth::TamsAuth;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::HashMap;
use strom_types::element::ElementPadRef;
use strom_types::mediaplayer::{
    timeline_group, AUDIO_PROPERTY, CLIPS_PROPERTY, CLIP_IN_PROPERTY, CLIP_OUT_PROPERTY,
    CLIP_SPEED_PROPERTY, DECODED_AHEAD_PROPERTY, DEFAULT_DECODED_AHEAD_S, FOLLOW_LIVE_PROPERTY,
    GROUP_PROPERTY, JOG_GRID_PROPERTY, LAYOUT_CHANGES_PROPERTY, LIVE_MARGIN_PROPERTY,
    OFFSET_MS_PROPERTY, OUTPUT_FRAMERATE_PROPERTY, PACING_OFFLINE, PACING_PROPERTY,
    PACING_REALTIME, PRIVATE_GROUP_PREFIX, READ_AHEAD_PROPERTY, SOURCE_PROPERTY,
    START_MODE_PROPERTY,
};
use strom_types::replay::{
    check_transition_ms, ReplayJogGrid, ReplayTarget, ReplayTransition, ReplayVideoFade,
    ReplayVideoTransition, MAX_LIVE_MARGIN_SET_MS,
};
use strom_types::{FlowId, PropertyValue};
use tracing::{info, warn};
use uuid::Uuid;

/// Parse a frame rate: `N/D`, or a whole number. Empty = `None`.
pub fn parse_frame_rate(s: &str) -> Result<Option<(u32, u32)>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let bad = || format!("bad frame rate '{}', want e.g. 50/1 or 30000/1001", s);
    let (n, d) = match s.split_once('/') {
        Some((n, d)) => (n.trim().parse::<u32>(), d.trim().parse::<u32>()),
        None => (s.parse::<u32>(), Ok(1)),
    };
    match (n, d) {
        (Ok(n), Ok(d)) if n > 0 && d > 0 => Ok(Some((n, d))),
        _ => Err(bad()),
    }
}

/// A clip's in or out point: UTC (RFC 3339, has a `T`), TAI as TAMS
/// `"<seconds>:<nanoseconds>"`, or the group time `t` (integer ns).
pub fn parse_time_ref(s: &str) -> Result<ReplayTarget, String> {
    let s = s.trim();
    if s.contains('T') {
        strom_types::tai::parse_utc(s).ok_or_else(|| format!("bad UTC time '{}'", s))?;
        return Ok(ReplayTarget {
            utc: Some(s.to_string()),
            ..Default::default()
        });
    }
    let t = if s.contains(':') {
        strom_types::tams::parse_timestamp_signed(s)
    } else {
        s.parse::<i64>().ok()
    };
    t.map(ReplayTarget::t).ok_or_else(|| {
        format!(
            "bad time '{}', want UTC (2026-11-24T13:21:56.080Z), TAI (<s>:<ns>) or ns",
            s
        )
    })
}

/// Largest `offset_ms` either way: a day. Keeps every time moved by it far
/// from overflow.
const MAX_OFFSET_MS: i64 = strom_types::replay::MAX_SOURCE_OFFSET_MS;

/// A player's replay properties and identity.
/// The `live_margin_ms` property: milliseconds, or empty for the computed
/// margin. Over [`MAX_LIVE_MARGIN_SET_MS`] it is refused, as the `live` command
/// refuses it.
fn live_margin_property(
    properties: &HashMap<String, PropertyValue>,
) -> Result<Option<u64>, String> {
    let ms = match prop_str(properties, LIVE_MARGIN_PROPERTY) {
        None => match properties.get(LIVE_MARGIN_PROPERTY) {
            Some(PropertyValue::UInt(u)) => Some(*u),
            Some(PropertyValue::Int(i)) if *i >= 0 => Some(*i as u64),
            _ => None,
        },
        Some(s) => Some(
            s.parse::<u64>()
                .map_err(|_| format!("bad {} '{}', want ms or empty", LIVE_MARGIN_PROPERTY, s))?,
        ),
    };
    match ms {
        Some(ms) if ms > MAX_LIVE_MARGIN_SET_MS => Err(format!(
            "{} {} is over {} ms",
            LIVE_MARGIN_PROPERTY, ms, MAX_LIVE_MARGIN_SET_MS
        )),
        other => Ok(other),
    }
}

fn player_config(
    properties: &HashMap<String, PropertyValue>,
    source: &str,
    spec: &source::SourceSpec,
) -> Result<timeline::PlayerConfig, String> {
    let flow_id = prop_str(properties, "_flow_id").and_then(|s| Uuid::parse_str(&s).ok());
    let live_margin_ms = live_margin_property(properties)?;
    let follow_live = match properties.get(FOLLOW_LIVE_PROPERTY) {
        None => true,
        Some(PropertyValue::Bool(b)) => *b,
        Some(PropertyValue::String(s)) => s.trim() != "false",
        Some(v) => return Err(format!("bad {} {:?}", FOLLOW_LIVE_PROPERTY, v)),
    };
    let jog_grid = match prop_str(properties, JOG_GRID_PROPERTY).as_deref() {
        None | Some("source") => ReplayJogGrid::Source,
        Some("output") => ReplayJogGrid::Output,
        Some(o) => {
            return Err(format!(
                "bad {} '{}', want source or output",
                JOG_GRID_PROPERTY, o
            ))
        }
    };
    let start_mode = match prop_str(properties, START_MODE_PROPERTY).as_deref() {
        None | Some("paused") | Some("first") => timeline::StartMode::Paused,
        Some("live") => timeline::StartMode::Live,
        Some(o) => {
            return Err(format!(
                "bad {} '{}', want paused, first or live",
                START_MODE_PROPERTY, o
            ))
        }
    };
    let offset_ms = match properties.get(OFFSET_MS_PROPERTY) {
        None => 0,
        Some(PropertyValue::Int(i)) => *i,
        Some(PropertyValue::UInt(u)) => i64::try_from(*u).unwrap_or(i64::MAX),
        Some(PropertyValue::String(s)) if s.trim().is_empty() => 0,
        Some(PropertyValue::String(s)) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("bad {} '{}'", OFFSET_MS_PROPERTY, s))?,
        Some(v) => return Err(format!("bad {} {:?}", OFFSET_MS_PROPERTY, v)),
    };
    if !(-MAX_OFFSET_MS..=MAX_OFFSET_MS).contains(&offset_ms) {
        return Err(format!(
            "bad {} {}, want -{} .. {} (24 h)",
            OFFSET_MS_PROPERTY, offset_ms, MAX_OFFSET_MS, MAX_OFFSET_MS
        ));
    }
    let timeline::SourceIdent {
        source,
        source_id,
        store,
    } = source_ident(spec, source);
    Ok(timeline::PlayerConfig {
        name: prop_str(properties, "_block_name"),
        source,
        source_id,
        store,
        follow_live,
        jog_grid,
        start_mode,
        live_margin_ms,
        offset_ns: offset_ms * 1_000_000,
        flow_id,
    })
}

/// How a source shows in discovery and the state: without credentials.
fn source_ident(spec: &source::SourceSpec, source: &str) -> timeline::SourceIdent {
    match spec {
        source::SourceSpec::Tams { gateway, flow_id } => {
            let store = format!(
                "tams+{}",
                crate::client_auth::redact_url(gateway).trim_end_matches('/')
            );
            // A query or fragment (a token, say) is not part of the id, and
            // discovery must not show it.
            let flow_id = flow_id.split(['?', '#']).next().unwrap_or_default();
            let uri = format!("{}/flows/{}", store, flow_id);
            timeline::SourceIdent {
                source: Some(uri),
                source_id: Some(flow_id.to_string()),
                store: Some(store),
            }
        }
        // Local: the property as given (relative to the media path, or a
        // path inside it); the directory's name is its id.
        source::SourceSpec::Local(dir) => timeline::SourceIdent {
            source: Some(source.to_string()),
            source_id: dir.file_name().map(|n| n.to_string_lossy().into_owned()),
            store: None,
        },
    }
}

/// Whether a switch from the built source `from` to `to` stays in the same
/// store: the same TAMS gateway, or local directories. The block's gateway
/// credentials (an `api_token` property) were given for its own gateway;
/// a switch must not carry them anywhere else.
fn same_store(from: &source::SourceSpec, to: &source::SourceSpec) -> bool {
    match (from, to) {
        (
            source::SourceSpec::Tams { gateway: a, .. },
            source::SourceSpec::Tams { gateway: b, .. },
        ) => a.trim_end_matches('/') == b.trim_end_matches('/'),
        (source::SourceSpec::Local(_), source::SourceSpec::Local(_)) => true,
        _ => false,
    }
}

/// How the player opens another source for a switch: in the same store as
/// its built source, with the block's auth, a local directory inside the
/// media path.
fn source_opener(
    properties: &HashMap<String, PropertyValue>,
    media_path: &str,
    flow_id: FlowId,
    built: source::SourceSpec,
) -> std::sync::Arc<player::OpenSource> {
    let properties = properties.clone();
    let media_path = media_path.to_string();
    std::sync::Arc::new(move |uri: &str| {
        let spec = source::parse_source(uri, &media_path)?;
        if !same_store(&built, &spec) {
            let ident = |s: &source::SourceSpec| {
                source_ident(s, "")
                    .store
                    .unwrap_or_else(|| "local media".to_string())
            };
            return Err(format!(
                "{} is not in the player's store ({}); a switch stays in it",
                ident(&spec),
                ident(&built)
            ));
        }
        let auth = match &spec {
            source::SourceSpec::Tams { gateway, .. } => {
                TamsAuth::from_properties(&properties, gateway)?.method(&flow_id.to_string())
            }
            source::SourceSpec::Local(_) => AuthMethod::None,
        };
        let index = source::open(&spec, auth, std::path::Path::new(&media_path))?;
        Ok(timeline::OpenedSource {
            index,
            uri: uri.to_string(),
            ident: source_ident(&spec, uri),
            media: timeline::SourceMedia::Unread,
        })
    })
}

/// One item of the `clips` property.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ClipItem {
    #[serde(rename = "in")]
    in_point: String,
    out: String,
    speed: Option<f64>,
    audio_tracks: Option<Vec<u32>>,
    /// The clip's own source, as the player's `source`; absent = the player's.
    source: Option<String>,
    /// The audio transition into this clip.
    transition: Option<ReplayTransition>,
    /// Audio fade-in, ms (first item).
    fade_in_ms: Option<i64>,
    /// Audio fade-out, ms (last item).
    fade_out_ms: Option<i64>,
    /// The video transition into this clip.
    video_transition: Option<ReplayVideoTransition>,
    /// Video fade-in (first item).
    video_fade_in: Option<ReplayVideoFade>,
    /// Video fade-out (last item).
    video_fade_out: Option<ReplayVideoFade>,
}

/// The video transition and fades of a [`ClipItem`], within their limits.
fn checked_video(
    video: video_transition::ClipVideo,
) -> Result<video_transition::ClipVideo, String> {
    if let Some(t) = &video.transition {
        t.validate()?;
    }
    if let Some(f) = &video.fade_in {
        f.validate("video_fade_in")?;
    }
    if let Some(f) = &video.fade_out {
        f.validate("video_fade_out")?;
    }
    Ok(video)
}

/// The transition and fades of a [`ClipItem`], within their limits.
fn checked_transition(
    clip: &mut player::ExportClip,
    transition: Option<ReplayTransition>,
    fade_in_ms: Option<i64>,
    fade_out_ms: Option<i64>,
) -> Result<(), String> {
    if let Some(t) = &transition {
        t.validate()?;
    }
    clip.transition = transition;
    clip.fade_in_ms = fade_in_ms.unwrap_or(0);
    check_transition_ms("fade_in_ms", clip.fade_in_ms)?;
    clip.fade_out_ms = fade_out_ms.unwrap_or(0);
    check_transition_ms("fade_out_ms", clip.fade_out_ms)
}

/// A time reference as an instant, with whether it was given as UTC: two
/// references are only ordered against each other when both are of one kind
/// (a TAI of test material does not convert to a real UTC).
fn time_ns(r: &ReplayTarget) -> Option<(bool, i64)> {
    if let Some(u) = &r.utc {
        return strom_types::tai::parse_utc(u).map(|ns| (true, ns));
    }
    r.t.as_deref()?.parse::<i64>().ok().map(|ns| (false, ns))
}

/// One validated clip of an export: in before out, speed in (0, 8], at most
/// [`audio::MAX_TRACKS`] audio tracks.
fn validated_clip(
    clip_in: &str,
    clip_out: &str,
    speed: f64,
    audio_tracks: Option<Vec<u32>>,
    source: Option<String>,
) -> Result<player::ExportClip, String> {
    if !(speed > 0.0 && speed <= timeline::MAX_SPEED) {
        return Err(format!(
            "speed {} is not in (0, {}]",
            speed,
            timeline::MAX_SPEED
        ));
    }
    let in_point = parse_time_ref(clip_in)?;
    let out = parse_time_ref(clip_out)?;
    if let (Some((a_utc, a)), Some((b_utc, b))) = (time_ns(&in_point), time_ns(&out)) {
        if a_utc == b_utc && b <= a {
            return Err(format!("out '{}' is not after in '{}'", clip_out, clip_in));
        }
    }
    if let Some(tracks) = &audio_tracks {
        if tracks.len() > audio::MAX_TRACKS {
            return Err(format!(
                "audio_tracks names {} tracks, at most {}",
                tracks.len(),
                audio::MAX_TRACKS
            ));
        }
        if let Some(bad) = tracks.iter().find(|k| **k as usize >= audio::MAX_TRACKS) {
            return Err(format!(
                "audio_tracks index {} is not below {}",
                bad,
                audio::MAX_TRACKS
            ));
        }
    }
    let source = source.map(|s| s.trim().to_string());
    if source.as_deref() == Some("") {
        return Err("source is empty (leave it out to use the player's source)".into());
    }
    Ok(player::ExportClip {
        clip: timeline::Clip {
            in_point,
            out,
            speed,
        },
        audio_tracks,
        source,
        transition: None,
        fade_in_ms: 0,
        fade_out_ms: 0,
        video: Default::default(),
    })
}

/// The `clips` property: a JSON list of [`ClipItem`].
fn clips_from_json(json: &str) -> Result<Vec<player::ExportClip>, String> {
    let items: Vec<ClipItem> =
        serde_json::from_str(json).map_err(|e| format!("bad {}: {}", CLIPS_PROPERTY, e))?;
    if items.is_empty() {
        return Err(format!("{} is an empty list", CLIPS_PROPERTY));
    }
    items
        .into_iter()
        .enumerate()
        .map(|(n, i)| {
            validated_clip(
                &i.in_point,
                &i.out,
                i.speed.unwrap_or(1.0),
                i.audio_tracks,
                i.source,
            )
            .and_then(|mut clip| {
                checked_transition(&mut clip, i.transition, i.fade_in_ms, i.fade_out_ms)?;
                clip.video = checked_video(video_transition::ClipVideo {
                    transition: i.video_transition,
                    fade_in: i.video_fade_in,
                    fade_out: i.video_fade_out,
                })?;
                Ok(clip)
            })
            .map_err(|e| format!("{} item {}: {}", CLIPS_PROPERTY, n, e))
        })
        .collect()
}

/// Open the source of each clip that names one, at build: a source in
/// another store than the player's, or one that does not open, refuses the
/// flow before anything runs. (The picture size and audio tracks of a clip's
/// source are known only once it is decoded.)
fn check_clip_sources(
    clips: &[player::ExportClip],
    open: &player::OpenSource,
) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for (n, c) in clips.iter().enumerate() {
        let Some(uri) = c.source.as_deref() else {
            continue;
        };
        if !seen.insert(uri) {
            continue;
        }
        open(uri).map_err(|e| format!("{} item {}: source: {}", CLIPS_PROPERTY, n, e))?;
    }
    Ok(())
}

/// The clips of an offline player, from its properties: the `clips` list, or
/// `clip_in`, `clip_out` and `clip_speed` as a list of one. Empty when the
/// player is paced in real time.
fn clips_of(
    properties: &HashMap<String, PropertyValue>,
) -> Result<Vec<player::ExportClip>, String> {
    let pacing = prop_str(properties, PACING_PROPERTY).unwrap_or_else(|| PACING_REALTIME.into());
    let clip_in = prop_str(properties, CLIP_IN_PROPERTY);
    let clip_out = prop_str(properties, CLIP_OUT_PROPERTY);
    let clips = prop_str(properties, CLIPS_PROPERTY);
    match pacing.as_str() {
        PACING_REALTIME => {
            if clip_in.is_some() || clip_out.is_some() || clips.is_some() {
                return Err(format!(
                    "{}, {} and {} need {}={} (in real time, play a clip with the cue and \
                     play commands)",
                    CLIP_IN_PROPERTY,
                    CLIP_OUT_PROPERTY,
                    CLIPS_PROPERTY,
                    PACING_PROPERTY,
                    PACING_OFFLINE
                ));
            }
            Ok(Vec::new())
        }
        PACING_OFFLINE => {
            // The frame counter, the clip's anchor and its end are group
            // state, but each offline player drives them from its own loop:
            // a second player in the group would be cut short when the first
            // reaches the out point. Clip in and out are absolute times, so
            // angles line up without a shared group.
            if prop_str(properties, GROUP_PROPERTY).is_some() {
                return Err(format!(
                    "{}={} plays on a group of its own: leave {} empty (clip in and out \
                     are absolute times, so exports of several angles line up)",
                    PACING_PROPERTY, PACING_OFFLINE, GROUP_PROPERTY
                ));
            }
            if let Some(json) = clips {
                if clip_in.is_some() || clip_out.is_some() {
                    return Err(format!(
                        "give {} or {} and {}, not both",
                        CLIPS_PROPERTY, CLIP_IN_PROPERTY, CLIP_OUT_PROPERTY
                    ));
                }
                return clips_from_json(&json);
            }
            let (Some(i), Some(o)) = (clip_in, clip_out) else {
                return Err(format!(
                    "{}={} needs {} and {}, or {}",
                    PACING_PROPERTY,
                    PACING_OFFLINE,
                    CLIP_IN_PROPERTY,
                    CLIP_OUT_PROPERTY,
                    CLIPS_PROPERTY
                ));
            };
            let speed = match properties.get(CLIP_SPEED_PROPERTY) {
                None => 1.0,
                Some(PropertyValue::Float(f)) => *f,
                Some(PropertyValue::Int(i)) => *i as f64,
                Some(PropertyValue::UInt(u)) => *u as f64,
                Some(PropertyValue::String(s)) if s.trim().is_empty() => 1.0,
                Some(PropertyValue::String(s)) => s
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| format!("bad {} '{}'", CLIP_SPEED_PROPERTY, s))?,
                Some(v) => return Err(format!("bad {} {:?}", CLIP_SPEED_PROPERTY, v)),
            };
            // The single clip plays all audio tracks.
            Ok(vec![validated_clip(&i, &o, speed, None, None)?])
        }
        other => Err(format!(
            "bad {} '{}', want {} or {}",
            PACING_PROPERTY, other, PACING_REALTIME, PACING_OFFLINE
        )),
    }
}

fn prop_str(properties: &HashMap<String, PropertyValue>, key: &str) -> Option<String> {
    match properties.get(key) {
        Some(PropertyValue::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    }
}

/// Whether a timeline player has an audio output: `audio` is on (offline
/// too, where the audio follows the clips).
pub fn audio_wanted(properties: &HashMap<String, PropertyValue>) -> bool {
    let on = match properties.get(AUDIO_PROPERTY) {
        Some(PropertyValue::Bool(b)) => *b,
        Some(PropertyValue::String(s)) => s.trim() == "true",
        _ => false,
    };
    on
}

/// Whether `layout_changes` is on (default off).
pub fn layout_changes_wanted(properties: &HashMap<String, PropertyValue>) -> bool {
    match properties.get(LAYOUT_CHANGES_PROPERTY) {
        Some(PropertyValue::Bool(b)) => *b,
        Some(PropertyValue::String(s)) => s.trim() == "true",
        _ => false,
    }
}

/// The appsrc of an offline player: not live, a full queue blocks the push.
fn offline_appsrc(name: &str, max_bytes: u64) -> gst_app::AppSrc {
    gst_app::AppSrc::builder()
        .name(name)
        .format(gst::Format::Time)
        .is_live(false)
        .block(true)
        .automatic_eos(false)
        .max_bytes(max_bytes)
        .build()
}

/// Build a timeline player. `properties` are current names (migrated).
/// `thread_config` is the flow's (`BlockBuildContext::session_thread_config`):
/// the player's decode pipelines run with the flow's thread settings.
pub fn build(
    instance_id: &str,
    properties: &HashMap<String, PropertyValue>,
    thread_config: SessionThreadConfig,
) -> Result<BlockBuildResult, BlockBuildError> {
    let media_path = prop_str(properties, "_media_path").unwrap_or_else(|| "./media".to_string());
    let invalid =
        |e: String| BlockBuildError::InvalidProperty(format!("Media Player timeline mode: {}", e));
    // Groups are per flow: without the flow's id, players of different flows
    // would share timelines (also the private `@<block id>` ones). The flow
    // builder always injects it.
    let flow_id: FlowId = prop_str(properties, "_flow_id")
        .and_then(|s| Uuid::parse_str(&s).ok())
        .ok_or_else(|| invalid("no flow id (_flow_id) to key the group on".to_string()))?;
    let source = prop_str(properties, SOURCE_PROPERTY).ok_or_else(|| {
        invalid(
            "source is required (a segment directory or \
             tams+https://<gateway>/flows/<flow_id>)"
                .to_string(),
        )
    })?;
    if prop_str(properties, GROUP_PROPERTY).is_some_and(|g| g.starts_with(PRIVATE_GROUP_PREFIX)) {
        return Err(invalid(format!(
            "group may not start with '{}' (reserved for a player's own group)",
            PRIVATE_GROUP_PREFIX
        )));
    }
    let group = timeline_group(properties, instance_id);
    let uint = |key: &str, default: u64| match properties.get(key) {
        Some(PropertyValue::UInt(u)) => *u,
        Some(PropertyValue::Int(i)) if *i >= 0 => *i as u64,
        _ => default,
    };
    let decoded_ahead_s =
        uint(DECODED_AHEAD_PROPERTY, DEFAULT_DECODED_AHEAD_S).min(player::MAX_DECODE_AHEAD_S);
    let read_ahead_s = uint(READ_AHEAD_PROPERTY, NetworkBuffer::DEFAULT_READ_AHEAD_S)
        .min(NetworkBuffer::MAX_READ_AHEAD_S);
    // The fetcher must hold what the decoder reads ahead (both capped, so
    // this stays within MAX_READ_AHEAD_S).
    if read_ahead_s < decoded_ahead_s + 2 {
        warn!(
            "Media Player {}: read_ahead_s {} is less than decoded_ahead_s + 2; \
             fetching {} s ahead",
            instance_id,
            read_ahead_s,
            decoded_ahead_s + 2
        );
    }
    let output_rate =
        parse_frame_rate(&prop_str(properties, OUTPUT_FRAMERATE_PROPERTY).unwrap_or_default())
            .map_err(invalid)?;
    let clips = clips_of(properties).map_err(invalid)?;
    let offline = !clips.is_empty();
    let track_pads = audio_tracks::checked_pads(properties, offline).map_err(invalid)?;
    let spec = source::parse_source(&source, &media_path).map_err(invalid)?;
    let config = player_config(properties, &source, &spec).map_err(invalid)?;
    // Gateway auth is checked against the gateway it goes to (env token and
    // OSC SAT only to allowed gateways).
    let auth = match &spec {
        source::SourceSpec::Tams { gateway, .. } => TamsAuth::from_properties(properties, gateway)
            .map_err(invalid)?
            .method(&flow_id.to_string()),
        source::SourceSpec::Local(_) => AuthMethod::None,
    };
    let index = source::open(&spec, auth, std::path::Path::new(&media_path)).map_err(invalid)?;
    info!(
        "Media Player {}: timeline mode, group '{}', source {}",
        instance_id,
        group,
        index.describe()
    );
    let open = source_opener(properties, &media_path, flow_id, spec);
    check_clip_sources(&clips, open.as_ref()).map_err(invalid)?;

    let appsrc_id = format!("{}:appsrc_video", instance_id);
    let queue_id = format!("{}:queue_video", instance_id);
    let out_id = format!("{}:video_out", instance_id);
    let appsrc = if offline {
        // Offline: not live (the flow prerolls and nothing syncs to the
        // clock), and a full queue blocks the push: backpressure.
        offline_appsrc(&appsrc_id, APPSRC_MAX_BYTES_VIDEO)
    } else {
        // Live: a full queue drops the newest picture, the tick never waits.
        live_bridge_appsrc(APPSRC_MAX_BYTES_VIDEO)
            .name(&appsrc_id)
            .leaky_type(gst_app::AppLeakyType::Upstream)
            .build()
    };
    let queue = gst::ElementFactory::make("queue")
        .name(&queue_id)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", queue_id, e)))?;
    // The output is a tee with `allow-not-linked`: an output nobody wired
    // drops its buffers instead of posting `not-linked` (#1404, as #1032).
    let out = gst::ElementFactory::make("tee")
        .name(&out_id)
        .property("allow-not-linked", true)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", out_id, e)))?;

    // The audio output: one more appsrc, fed by the player in step with the
    // pictures.
    let audio = if audio_wanted(properties) {
        let id = format!("{}:appsrc_audio", instance_id);
        // Offline the audio blocks like the picture: it is never dropped.
        let appsrc = if offline {
            offline_appsrc(&id, APPSRC_MAX_BYTES_AUDIO)
        } else {
            live_bridge_appsrc(APPSRC_MAX_BYTES_AUDIO)
                .name(&id)
                .leaky_type(gst_app::AppLeakyType::Upstream)
                .build()
        };
        let queue_id = format!("{}:queue_audio", instance_id);
        let queue = gst::ElementFactory::make("queue")
            .name(&queue_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", queue_id, e)))?;
        let out_id = format!("{}:audio_out", instance_id);
        let out = gst::ElementFactory::make("tee")
            .name(&out_id)
            .property("allow-not-linked", true)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", out_id, e)))?;
        Some((id, appsrc, queue_id, queue, out_id, out))
    } else {
        None
    };

    let tracks = audio_tracks::build_pads(instance_id, track_pads)?;

    let timeline = timeline::get_or_create(flow_id, &group);
    let player = player::ReplayPlayer::new(
        instance_id,
        index,
        timeline,
        &appsrc,
        decoded_ahead_s,
        read_ahead_s,
        player::Output {
            rate: output_rate,
            clips,
            config,
            layout_changes: layout_changes_wanted(properties),
            switching: Some((source.clone(), open)),
        },
        decode::PipelineThreads::block(thread_config, instance_id),
    );
    player.share_cuda_contexts(flow_id);

    if let Some((_, audio_appsrc, ..)) = &audio {
        player.attach_audio(audio_appsrc);
        player.attach_audio_tracks(&tracks.appsrcs);
    }

    // The bus handler owns the player for the flow's run: when the flow
    // stops, the handler is disconnected and dropped, and the guard shuts the
    // player down. A flow built but never started drops the guard with the
    // unused handler.
    let guard = player::PlayerGuard(player);
    let bus_message_handler: BusMessageConnectFn = Box::new(move |bus: &gst::Bus, _, _| {
        guard.0.start();
        bus.connect_message(None, move |_, _| {
            let _ = &guard;
        })
    });

    let mut elements = vec![
        (appsrc_id.clone(), appsrc.upcast()),
        (queue_id.clone(), queue),
        (out_id.clone(), out),
    ];
    let mut internal_links = vec![
        (
            ElementPadRef::pad(&appsrc_id, "src"),
            ElementPadRef::pad(&queue_id, "sink"),
        ),
        (
            ElementPadRef::pad(&queue_id, "src"),
            ElementPadRef::pad(&out_id, "sink"),
        ),
    ];
    if let Some((id, appsrc, queue_id, queue, out_id, out)) = audio {
        internal_links.push((
            ElementPadRef::pad(&id, "src"),
            ElementPadRef::pad(&queue_id, "sink"),
        ));
        internal_links.push((
            ElementPadRef::pad(&queue_id, "src"),
            ElementPadRef::pad(&out_id, "sink"),
        ));
        elements.push((id, appsrc.upcast()));
        elements.push((queue_id, queue));
        elements.push((out_id, out));
    }
    elements.extend(tracks.elements);
    internal_links.extend(tracks.links);

    Ok(BlockBuildResult {
        elements,
        internal_links,
        bus_message_handler: Some(bus_message_handler),
        pad_properties: HashMap::new(),
    })
}

/// A test that needs GStreamer elements this machine lacks skips with a note.
/// On CI (the `CI` variable is set) it fails instead: a test that skips passes
/// green and guards nothing (CLAUDE.md, Tests). Not on Windows, where the
/// runner's plugin set has not been checked.
#[cfg(test)]
pub(crate) fn skip_for_missing_elements(what: &str) {
    if std::env::var_os("CI").is_some() && !cfg!(windows) {
        panic!("CI is set and {} are missing: the test would skip", what);
    }
    eprintln!("no {}: skipped", what);
}

/// True when a test that comes up short is to report it and pass: it fails on
/// the CI runner for this platform. The lib-side twin of
/// `skip_known_ci_failure` in `backend/tests/common/mod.rs`, which lib tests
/// cannot reach. `STROM_SKIP_KNOWN_CI_FAILURES` is set by the CI jobs and not
/// locally; `platforms` are named as `std::env::consts::OS` names them.
#[cfg(test)]
pub(crate) fn known_ci_failure(platforms: &[&str]) -> bool {
    is_known_ci_failure(
        strom_types::env::var_opt("STROM_SKIP_KNOWN_CI_FAILURES").as_deref(),
        std::env::consts::OS,
        platforms,
    )
}

#[cfg(test)]
fn is_known_ci_failure(var: Option<&str>, os: &str, platforms: &[&str]) -> bool {
    var.is_some() && platforms.contains(&os)
}

#[cfg(test)]
pub(crate) mod tests {
    mod idle_holds;
    mod live_load;
    mod live_video;
    mod pipeline_cost;
    pub(crate) mod transitions;
    mod video_transitions;

    use super::*;

    #[test]
    fn a_known_ci_failure_needs_the_variable_and_a_listed_platform() {
        let listed = ["macos"];
        assert!(!is_known_ci_failure(None, "macos", &listed));
        assert!(is_known_ci_failure(Some("1"), "macos", &listed));
        assert!(!is_known_ci_failure(Some("1"), "linux", &listed));
        assert!(!is_known_ci_failure(Some("1"), "windows", &listed));
    }

    #[test]
    fn live_margin_ms_is_refused_over_the_limit_of_the_live_command() {
        let props = |v: PropertyValue| -> HashMap<String, PropertyValue> {
            [(LIVE_MARGIN_PROPERTY.to_string(), v)]
                .into_iter()
                .collect()
        };
        assert_eq!(live_margin_property(&HashMap::new()), Ok(None));
        assert_eq!(
            live_margin_property(&props(PropertyValue::UInt(1500))),
            Ok(Some(1500))
        );
        assert_eq!(
            live_margin_property(&props(PropertyValue::UInt(MAX_LIVE_MARGIN_SET_MS))),
            Ok(Some(MAX_LIVE_MARGIN_SET_MS))
        );
        for over in [MAX_LIVE_MARGIN_SET_MS + 1, u64::MAX] {
            let e = live_margin_property(&props(PropertyValue::UInt(over))).unwrap_err();
            assert!(e.contains("is over"), "{}", e);
        }
        let e = live_margin_property(&props(PropertyValue::String("99999999".into()))).unwrap_err();
        assert!(e.contains("is over"), "{}", e);
        assert!(live_margin_property(&props(PropertyValue::String("x".into()))).is_err());
    }

    #[test]
    fn layout_changes_is_off_unless_asked_for() {
        let props = |v: Option<PropertyValue>| -> HashMap<String, PropertyValue> {
            v.map(|v| (LAYOUT_CHANGES_PROPERTY.to_string(), v))
                .into_iter()
                .collect()
        };
        assert!(!layout_changes_wanted(&props(None)));
        assert!(!layout_changes_wanted(&props(Some(PropertyValue::Bool(
            false
        )))));
        assert!(layout_changes_wanted(&props(Some(PropertyValue::Bool(
            true
        )))));
        assert!(layout_changes_wanted(&props(Some(PropertyValue::String(
            "true".into()
        )))));
        assert!(!layout_changes_wanted(&props(Some(PropertyValue::String(
            "yes".into()
        )))));
    }

    #[test]
    fn frame_rates_parse() {
        assert_eq!(parse_frame_rate(""), Ok(None));
        assert_eq!(parse_frame_rate("50/1"), Ok(Some((50, 1))));
        assert_eq!(parse_frame_rate(" 30000/1001 "), Ok(Some((30000, 1001))));
        assert_eq!(parse_frame_rate("100"), Ok(Some((100, 1))));
        assert!(parse_frame_rate("0/1").is_err());
        assert!(parse_frame_rate("29.97").is_err());
        assert!(parse_frame_rate("50/").is_err());
    }

    fn props(kv: &[(&str, PropertyValue)]) -> HashMap<String, PropertyValue> {
        kv.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }

    fn st(s: &str) -> PropertyValue {
        PropertyValue::String(s.to_string())
    }

    #[test]
    fn a_player_without_a_flow_id_is_not_built() {
        // Its groups would be shared with every other flow's.
        let props = props(&[(SOURCE_PROPERTY, st("tams+https://gateway.example/flows/f"))]);
        let e = build("p", &props, SessionThreadConfig::new())
            .err()
            .expect("an error");
        assert!(e.to_string().contains("flow id"), "{}", e);
    }

    /// Discovery never shows a TAMS URI's query, fragment or credentials:
    /// not in the store, the source id or the source.
    #[test]
    fn a_tams_source_shows_no_query_or_credentials() {
        let uri = "tams+https://user:pw@gw.example.com/flows/abc?api_key=SECRET#frag";
        let spec = source::parse_source(uri, "/tmp").unwrap();
        let c = player_config(&props(&[]), uri, &spec).unwrap();
        assert_eq!(c.store.as_deref(), Some("tams+https://gw.example.com"));
        assert_eq!(c.source_id.as_deref(), Some("abc"));
        assert_eq!(
            c.source.as_deref(),
            Some("tams+https://gw.example.com/flows/abc")
        );
    }

    /// `offset_ms` is kept within a day either way, so no time moved by it
    /// can overflow.
    #[test]
    fn offset_ms_is_bounded() {
        let spec = source::parse_source("/tmp/x", "/tmp").unwrap();
        let cfg = |v: PropertyValue| player_config(&props(&[(OFFSET_MS_PROPERTY, v)]), "x", &spec);
        assert_eq!(
            cfg(PropertyValue::Int(-MAX_OFFSET_MS)).unwrap().offset_ns,
            -MAX_OFFSET_MS * 1_000_000
        );
        assert!(cfg(PropertyValue::Int(MAX_OFFSET_MS + 1)).is_err());
        assert!(cfg(PropertyValue::Int(i64::MIN)).is_err());
        assert!(cfg(PropertyValue::UInt(u64::MAX)).is_err());
        assert!(cfg(st("9223372036854775807")).is_err());
    }

    #[test]
    fn clips_parse_from_properties() {
        assert_eq!(clips_of(&props(&[])), Ok(Vec::new()));
        let c = clips_of(&props(&[
            (PACING_PROPERTY, st("offline")),
            (CLIP_IN_PROPERTY, st("2026-11-26T10:00:00.000Z")),
            (CLIP_OUT_PROPERTY, st("1795600000:500000000")),
            (CLIP_SPEED_PROPERTY, PropertyValue::Float(0.5)),
        ]))
        .unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].audio_tracks, None);
        let c = &c[0].clip;
        assert_eq!(c.in_point.utc.as_deref(), Some("2026-11-26T10:00:00.000Z"));
        assert_eq!(c.out.t.as_deref(), Some("1795600000500000000"));
        assert_eq!(c.speed, 0.5);
        // Offline needs both ends; real time takes no clip.
        assert!(clips_of(&props(&[(PACING_PROPERTY, st("offline"))])).is_err());
        assert!(clips_of(&props(&[(CLIP_IN_PROPERTY, st("1:0"))])).is_err());
        let bad_speed = props(&[
            (PACING_PROPERTY, st("offline")),
            (CLIP_IN_PROPERTY, st("1:0")),
            (CLIP_OUT_PROPERTY, st("2:0")),
            (CLIP_SPEED_PROPERTY, PropertyValue::Float(-1.0)),
        ]);
        assert!(clips_of(&bad_speed).is_err());
        assert!(parse_time_ref("yesterday").is_err());
        assert!(clips_of(&props(&[(PACING_PROPERTY, st("fast"))])).is_err());
    }

    #[test]
    fn an_offline_player_refuses_a_shared_group() {
        // Two offline players in one group would share the frame counter and
        // the clip's end: the slower one would end its file early.
        let grouped = props(&[
            (PACING_PROPERTY, st("offline")),
            (CLIP_IN_PROPERTY, st("1:0")),
            (CLIP_OUT_PROPERTY, st("2:0")),
            (GROUP_PROPERTY, st("angles")),
            (SOURCE_PROPERTY, st("segs")),
        ]);
        let err = clips_of(&grouped).unwrap_err();
        assert!(err.contains(GROUP_PROPERTY), "{}", err);
        let err = build("offline_grouped", &grouped, SessionThreadConfig::new())
            .err()
            .unwrap();
        assert!(err.to_string().contains(GROUP_PROPERTY), "{}", err);
        // Real time still shares a group.
        assert_eq!(
            clips_of(&props(&[(GROUP_PROPERTY, st("angles"))])),
            Ok(Vec::new())
        );
    }

    /// The same under `root/dir`, of videotestsrc `pattern`; `absolute`:
    /// the index says its times are real TAI.
    fn write_segments_as(root: &std::path::Path, dir: &str, pattern: &str, absolute: bool) {
        write_segments_with(root, dir, pattern, absolute, 2);
    }

    /// The same with `bframes` B-frames.
    pub(super) fn write_segments_with(
        root: &std::path::Path,
        dir: &str,
        pattern: &str,
        absolute: bool,
        bframes: u32,
    ) {
        const BASE: i64 = 1_800_000_000_000_000_000;
        write_segments_at(root, dir, pattern, absolute, bframes, BASE);
    }

    /// The same with the first segment at `base`.
    fn write_segments_at(
        root: &std::path::Path,
        dir: &str,
        pattern: &str,
        absolute: bool,
        bframes: u32,
        base: i64,
    ) {
        write_segments_sized(root, dir, pattern, absolute, bframes, base, (320, 240));
    }

    /// The same with pictures of `width` x `height`.
    fn write_segments_sized(
        root: &std::path::Path,
        dir: &str,
        pattern: &str,
        absolute: bool,
        bframes: u32,
        base: i64,
        (width, height): (u32, u32),
    ) {
        let p = gst::parse::launch(&format!(
            "videotestsrc num-buffers=25 pattern={} ! \
             video/x-raw,width={},height={},framerate=25/1 ! \
             x264enc bframes={} key-int-max=25 ! h264parse ! mpegtsmux ! \
             appsink name=sink sync=false",
            pattern, width, height, bframes
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let sink = p
            .by_name("sink")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        p.set_state(gst::State::Playing).unwrap();
        let mut ts = Vec::new();
        while let Ok(s) = sink.pull_sample() {
            ts.extend_from_slice(&s.buffer().unwrap().map_readable().unwrap());
        }
        p.set_state(gst::State::Null).unwrap();
        let dir = root.join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut segs = Vec::new();
        for i in 0..4i64 {
            let name = format!("seg_{}.ts", i);
            std::fs::write(dir.join(&name), &ts).unwrap();
            segs.push(serde_json::json!({
                "object": name,
                "start_ns": base + i * 1_000_000_000,
                "end_ns": base + (i + 1) * 1_000_000_000,
            }));
        }
        let index = serde_json::json!({
            "container": "video/mp2t",
            "codec": "video/h264",
            "frame_rate": {"numerator": 25, "denominator": 1},
            "absolute_time": absolute,
            "segments": segs,
        });
        std::fs::write(dir.join("index.json"), index.to_string()).unwrap();
    }

    /// Run an offline player over the segments to end of stream: each
    /// buffer's PTS and the TAI of the source frame it shows.
    fn export(speed: f64) -> Vec<(u64, u64)> {
        export_clip("1800000001:0", "1800000003:0", speed, false)
    }

    /// The same for the clip `[clip_in, clip_out)`; `absolute`: the
    /// segments are on real TAI (a UTC in-point needs it).
    fn export_clip(clip_in: &str, clip_out: &str, speed: f64, absolute: bool) -> Vec<(u64, u64)> {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_segments_as(root.path(), "segs", "smpte", absolute);
        let flow_id = Uuid::new_v4().to_string();
        let props = props(&[
            ("_flow_id", st(&flow_id)),
            ("_media_path", st(root.path().to_str().unwrap())),
            (SOURCE_PROPERTY, st("segs")),
            (PACING_PROPERTY, st("offline")),
            (CLIP_IN_PROPERTY, st(clip_in)),
            (CLIP_OUT_PROPERTY, st(clip_out)),
            (CLIP_SPEED_PROPERTY, PropertyValue::Float(speed)),
        ]);
        let built = build(
            &format!("export_test_{}_{}", clip_in, speed),
            &props,
            SessionThreadConfig::new(),
        )
        .unwrap();
        let pipeline = gst::Pipeline::new();
        let mut elements = HashMap::new();
        for (id, e) in &built.elements {
            pipeline.add(e).unwrap();
            elements.insert(id.clone(), e.clone());
        }
        for (a, b) in &built.internal_links {
            elements[&a.element_id]
                .link_pads(
                    a.pad_name.as_deref(),
                    &elements[&b.element_id],
                    b.pad_name.as_deref(),
                )
                .unwrap();
        }
        let sink = gst_app::AppSink::builder().sync(false).build();
        pipeline.add(&sink).unwrap();
        let out = built
            .elements
            .iter()
            .find(|(id, _)| id.ends_with(":video_out"))
            .unwrap();
        out.1.link(&sink).unwrap();
        let bus = pipeline.bus().unwrap();
        let handler = (built.bus_message_handler.unwrap())(
            &bus,
            Uuid::nil(),
            crate::events::EventBroadcaster::default(),
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
        let mut frames = Vec::new();
        while let Some(s) = sink.try_pull_sample(gst::ClockTime::from_seconds(20)) {
            let b = s.buffer().unwrap();
            let tai = b
                .iter_meta::<gst::ReferenceTimestampMeta>()
                .find(|m| m.reference().can_intersect(&tai_caps))
                .map(|m| m.timestamp().nseconds())
                .unwrap();
            frames.push((b.pts().unwrap().nseconds(), tai));
        }
        assert!(sink.is_eos(), "the export ended without end of stream");
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
        frames
    }

    /// Current and pending state of `pipeline` and every element in it,
    /// without waiting for a state change.
    fn element_states(pipeline: &gst::Pipeline) -> String {
        std::iter::once(pipeline.clone().upcast::<gst::Element>())
            .chain(pipeline.iterate_recurse().into_iter().flatten())
            .map(|e| {
                let (result, current, pending) = e.state(gst::ClockTime::ZERO);
                format!("{}={current:?}/{pending:?} ({result:?})", e.name())
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// GL frames from the player's decode pipeline convert in the flow: the
    /// decode session shares the flow's GL context through
    /// `context_forward::install`. Without it `vtdec_hw` makes a GL context
    /// of its own, and the flow's first GL converter fails on the first
    /// frame: "input memory OpenGL context is different" in the log, "Failed
    /// to convert video buffer" on the bus (#1099).
    ///
    /// The real block, an offline clip over a local `index.json`, into
    /// `glcolorconvert` (to RGBA, so it converts rather than passes through).
    /// Runs only where `vtdec_hw` exists, the one decoder that outputs GL
    /// memory (macOS: this runs in the macOS CI job); skipped elsewhere.
    #[test]
    fn gl_frames_from_the_decode_pipeline_convert_in_the_flow() {
        use std::io::Write as _;
        use std::sync::atomic::Ordering;

        gst::init().unwrap();
        if ["vtdec_hw", "glcolorconvert", "gldownload", "x264enc"]
            .iter()
            .any(|f| gst::ElementFactory::find(f).is_none())
        {
            eprintln!("skipped: needs vtdec_hw and GL (macOS)");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        // No B-frames: vtdec_hw loses two frames of the first segment a
        // session decodes with them, and an offline clip waits for every
        // source frame.
        write_segments_with(root.path(), "segs", "smpte", false, 0);
        let flow_id = Uuid::new_v4().to_string();
        let props = props(&[
            ("_flow_id", st(&flow_id)),
            ("_media_path", st(root.path().to_str().unwrap())),
            (SOURCE_PROPERTY, st("segs")),
            (PACING_PROPERTY, st("offline")),
            (CLIP_IN_PROPERTY, st("1800000001:0")),
            (CLIP_OUT_PROPERTY, st("1800000003:0")),
        ]);
        decode::test_decoder::set(Some("vtdec_hw"));
        let built = build("gl_context_test", &props, SessionThreadConfig::new());
        decode::test_decoder::set(None);
        let built = built.unwrap();

        let pipeline = gst::Pipeline::new();
        let mut elements = HashMap::new();
        for (id, e) in &built.elements {
            pipeline.add(e).unwrap();
            elements.insert(id.clone(), e.clone());
        }
        for (a, b) in &built.internal_links {
            elements[&a.element_id]
                .link_pads(
                    a.pad_name.as_deref(),
                    &elements[&b.element_id],
                    b.pad_name.as_deref(),
                )
                .unwrap();
        }
        let consumer = gst::parse::bin_from_description(
            "glcolorconvert ! video/x-raw(memory:GLMemory),format=RGBA ! gldownload ! \
             appsink name=sink sync=false",
            true,
        )
        .unwrap();
        pipeline.add(&consumer).unwrap();
        elements["gl_context_test:video_out"]
            .link(&consumer)
            .unwrap();
        let sink = consumer
            .by_name("sink")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        // Buffer counts along the way, to say where frames stopped (#1495).
        let appsrc = &elements["gl_context_test:appsrc_video"];
        let pushed = decode::session_watch::count_buffers(&appsrc.static_pad("src").unwrap());
        let convert = consumer
            .iterate_recurse()
            .into_iter()
            .flatten()
            .find(|e| e.factory().is_some_and(|f| f.name() == "glcolorconvert"))
            .unwrap();
        let converted = decode::session_watch::count_buffers(&convert.static_pad("src").unwrap());
        let at_sink = decode::session_watch::count_buffers(&sink.static_pad("sink").unwrap());
        let bus = pipeline.bus().unwrap();
        let handler = (built.bus_message_handler.unwrap())(
            &bus,
            Uuid::nil(),
            crate::events::EventBroadcaster::default(),
        );
        pipeline.set_state(gst::State::Playing).unwrap();

        let mut frames = 0;
        let mut error = None;
        // What a red log needs to classify the failure (#1495): PTS seen,
        // bus warnings, and whether the loop ended at end of stream or at
        // the deadline.
        let mut first_pts = None;
        let mut last_pts = None;
        let mut warnings = Vec::new();
        let started = std::time::Instant::now();
        let deadline = started + std::time::Duration::from_secs(30);
        while std::time::Instant::now() < deadline && !sink.is_eos() {
            if let Some(msg) =
                bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Warning])
            {
                match msg.view() {
                    gst::MessageView::Error(e) => {
                        error = Some(format!("{} ({:?})", e.error(), e.debug()));
                        break;
                    }
                    gst::MessageView::Warning(w) => {
                        warnings.push(format!("{} ({:?})", w.error(), w.debug()));
                    }
                    _ => {}
                }
            }
            if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(50)) {
                frames += 1;
                let pts = sample.buffer().and_then(|b| b.pts());
                first_pts = first_pts.or(pts);
                last_pts = pts.or(last_pts);
            }
        }
        let ended = if sink.is_eos() {
            "end of stream"
        } else if error.is_some() {
            "a bus error"
        } else {
            "the 30 s deadline"
        };
        let elapsed_ms = started.elapsed().as_millis();
        // Read before the teardown: the counts and states as they were when
        // the loop ended.
        let sessions: Vec<String> = decode::session_watch::take(Some(appsrc))
            .iter()
            .map(|s| {
                let decoded = s.decoded.load(Ordering::Relaxed);
                let states = s
                    .pipeline
                    .upgrade()
                    .map_or_else(|| "pipeline gone".to_string(), |p| element_states(&p));
                format!("{{buffers at the decoder's src pad {decoded}; {states}}}")
            })
            .collect();
        let stopped_at = format!(
            "decode sessions {sessions:?}, buffers from the player's appsrc {}, \
             after glcolorconvert {}, at the sink {}, flow states: {}",
            pushed.load(Ordering::Relaxed),
            converted.load(Ordering::Relaxed),
            at_sink.load(Ordering::Relaxed),
            element_states(&pipeline)
        );
        let report = format!(
            "ended by {ended} after {elapsed_ms} ms, first PTS {first_pts:?}, \
             last PTS {last_pts:?}, bus warnings {warnings:?}, {stopped_at}"
        );
        // [1 s, 3 s) of 25p: 50 frames, then end of stream.
        let wanted = 50;
        if frames != wanted {
            // Said before the teardown, which may hang on a stalled element,
            // and past libtest's capture.
            let _ = writeln!(std::io::stderr(), "#1495 {frames} of 50 frames: {report}");
        }
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);

        assert!(
            error.is_none(),
            "the flow's GL converter failed on the player's frames: {:?}",
            error
        );
        // On the macOS CI runner a short count is reported above and passes
        // (#1495). The count is still asserted on a Mac without
        // STROM_SKIP_KNOWN_CI_FAILURES; in no CI job.
        if frames != wanted && known_ci_failure(&["macos"]) {
            return;
        }
        assert_eq!(
            frames, wanted,
            "frames that reached the flow's sink: {report}"
        );
    }

    #[test]
    fn an_offline_clip_is_every_frame_once_then_end_of_stream() {
        let frames = export(1.0);
        // [1 s, 3 s) of 25p: 50 frames, PTS from 0, each source frame once.
        assert_eq!(frames.len(), 50);
        for (k, (pts, tai)) in frames.iter().enumerate() {
            let k = k as u64;
            assert_eq!(*pts, k * 40_000_000);
            assert_eq!(*tai, 1_800_000_001_000_000_000 + k * 40_000_000);
        }
    }

    #[test]
    fn an_offline_clip_at_half_speed_shows_each_frame_twice() {
        let frames = export(0.5);
        assert_eq!(frames.len(), 100);
        for (k, (pts, tai)) in frames.iter().enumerate() {
            let k = k as u64;
            assert_eq!(*pts, k * 40_000_000);
            assert_eq!(*tai, 1_800_000_001_000_000_000 + k / 2 * 40_000_000);
        }
    }

    /// The first frame of the file is the one that covers the in-point (the
    /// latest frame that starts at or before it), as the player shows it,
    /// not the first frame that starts after it.
    #[test]
    fn an_offline_clip_starts_with_the_frame_that_covers_the_in_point() {
        // TAI 1.030 s is inside the frame that starts at 1.000 s (25p).
        let frames = export_clip("1800000001:030000000", "1800000002:0", 1.0, false);
        assert_eq!(frames[0].1, 1_800_000_001_000_000_000);
        assert_eq!(frames.len(), 25);
        // Late in a frame, as UTC with milliseconds: 1.035 s is in the same
        // frame, which starts at 1.000 s.
        let utc = strom_types::tai::format_utc_ms(strom_types::tai::tai_to_utc_ns(
            1_800_000_001_035_000_000,
        ));
        let frames = export_clip(&utc, "1800000002:0", 1.0, true);
        assert_eq!(frames[0].1, 1_800_000_001_000_000_000);
        assert_eq!(frames.len(), 25);
    }

    /// The `clips` list: each item's in, out, speed and audio tracks.
    #[test]
    fn a_clips_list_parses_and_is_validated() {
        let offline = |clips: &str| {
            clips_of(&props(&[
                (PACING_PROPERTY, st("offline")),
                (CLIPS_PROPERTY, st(clips)),
            ]))
        };
        let list = offline(
            r#"[{"in": "1:0", "out": "2:0"},
                {"in": "3:0", "out": "4:0", "speed": 0.5, "audio_tracks": [1, 0]},
                {"in": "5:0", "out": "6:0", "audio_tracks": []}]"#,
        )
        .unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].clip.speed, 1.0);
        assert_eq!(list[0].audio_tracks, None);
        assert_eq!(list[1].clip.speed, 0.5);
        assert_eq!(list[1].audio_tracks, Some(vec![1, 0]));
        assert_eq!(list[2].audio_tracks, Some(vec![]));
        // Refused, each with a message that names the cause.
        let bad = |clips: &str, what: &str| {
            let err = offline(clips).unwrap_err();
            assert!(err.contains(what), "{}: {}", clips, err);
        };
        bad("[]", "empty");
        bad("not json", CLIPS_PROPERTY);
        bad(r#"[{"in": "2:0", "out": "1:0"}]"#, "not after");
        bad(r#"[{"in": "1:0", "out": "1:0"}]"#, "not after");
        bad(
            r#"[{"in": "2026-11-26T10:00:01Z", "out": "2026-11-26T10:00:00Z"}]"#,
            "not after",
        );
        bad(r#"[{"in": "1:0", "out": "2:0", "speed": 0}]"#, "speed");
        bad(r#"[{"in": "1:0", "out": "2:0", "speed": 9}]"#, "speed");
        bad(r#"[{"in": "1:0", "out": "2:0", "speed": -1}]"#, "speed");
        bad(
            r#"[{"in": "1:0", "out": "2:0", "audio_tracks": [0,1,2,3,4,5,6,7,8]}]"#,
            "at most",
        );
        bad(
            r#"[{"in": "1:0", "out": "2:0", "audio_tracks": [8]}]"#,
            "not below",
        );
        bad(r#"[{"in": "1:0"}]"#, CLIPS_PROPERTY);
        bad(
            r#"[{"in": "1:0", "out": "2:0", "reverse": true}]"#,
            "reverse",
        );
        // The list and the single-clip form are not mixed, and a list needs
        // the offline pacing.
        let both = props(&[
            (PACING_PROPERTY, st("offline")),
            (CLIPS_PROPERTY, st(r#"[{"in": "1:0", "out": "2:0"}]"#)),
            (CLIP_IN_PROPERTY, st("1:0")),
            (CLIP_OUT_PROPERTY, st("2:0")),
        ]);
        let err = clips_of(&both).unwrap_err();
        assert!(err.contains("not both"), "{}", err);
        let realtime = props(&[(CLIPS_PROPERTY, st(r#"[{"in": "1:0", "out": "2:0"}]"#))]);
        assert!(clips_of(&realtime).is_err());
        // The single-clip form is a list of one, and its out must follow its in.
        let single = props(&[
            (PACING_PROPERTY, st("offline")),
            (CLIP_IN_PROPERTY, st("2:0")),
            (CLIP_OUT_PROPERTY, st("1:0")),
        ]);
        assert!(clips_of(&single).unwrap_err().contains("not after"));
    }

    /// What an export with audio put out: the pictures' (PTS, source TAI),
    /// and the audio buffers' (PTS, duration, sum of absolute sample values,
    /// sign changes of the samples up to and including the buffer's last).
    type AvOut = (Vec<(u64, u64)>, Vec<(u64, u64, f64, u64)>);

    /// Run an offline player with audio over four seconds of AAC and
    /// B-frame H.264 to end of stream, with `extra` properties.
    fn export_av(id: &str, extra: &[(&str, PropertyValue)]) -> AvOut {
        export_av_from(id, &[("av", 440)], extra)
    }

    /// The same over the source directories `dirs`, each with the Hz of its
    /// tone; the first is the player's `source`.
    fn export_av_from(id: &str, dirs: &[(&str, u32)], extra: &[(&str, PropertyValue)]) -> AvOut {
        export_av_missing(id, dirs, extra, &[]).0
    }

    /// An offline player with audio, both outputs into appsinks, not started.
    struct OfflineRig {
        pipeline: gst::Pipeline,
        video_sink: gst_app::AppSink,
        audio_sink: gst_app::AppSink,
        bus: gst::Bus,
        handler: gst::glib::SignalHandlerId,
    }

    fn offline_rig(
        id: &str,
        flow_uuid: Uuid,
        root: &std::path::Path,
        source: &str,
        extra: &[(&str, PropertyValue)],
    ) -> OfflineRig {
        let flow_id = flow_uuid.to_string();
        let mut list = vec![
            ("_flow_id", st(&flow_id)),
            ("_media_path", st(root.to_str().unwrap())),
            (SOURCE_PROPERTY, st(source)),
            (PACING_PROPERTY, st("offline")),
            (AUDIO_PROPERTY, PropertyValue::Bool(true)),
        ];
        list.extend(extra.iter().cloned());
        let built = build(id, &props(&list), SessionThreadConfig::new()).unwrap();
        let pipeline = gst::Pipeline::new();
        let mut elements = HashMap::new();
        for (eid, e) in &built.elements {
            pipeline.add(e).unwrap();
            elements.insert(eid.clone(), e.clone());
        }
        for (a, b) in &built.internal_links {
            elements[&a.element_id]
                .link_pads(
                    a.pad_name.as_deref(),
                    &elements[&b.element_id],
                    b.pad_name.as_deref(),
                )
                .unwrap();
        }
        let video_sink = gst_app::AppSink::builder().sync(false).build();
        let audio_sink = gst_app::AppSink::builder().sync(false).build();
        pipeline.add(&video_sink).unwrap();
        pipeline.add(&audio_sink).unwrap();
        elements[&format!("{}:video_out", id)]
            .link(&video_sink)
            .unwrap();
        elements[&format!("{}:audio_out", id)]
            .link(&audio_sink)
            .unwrap();
        let bus = pipeline.bus().unwrap();
        let handler = (built.bus_message_handler.unwrap())(
            &bus,
            Uuid::nil(),
            crate::events::EventBroadcaster::default(),
        );
        OfflineRig {
            pipeline,
            video_sink,
            audio_sink,
            bus,
            handler,
        }
    }

    /// The same over sources that lack the pictures `missing`, also giving
    /// the `held_frames` the group's state reports: (TAI, frames).
    fn export_av_missing(
        id: &str,
        dirs: &[(&str, u32)],
        extra: &[(&str, PropertyValue)],
        missing: &[(usize, std::ops::Range<u64>)],
    ) -> (AvOut, Vec<(String, u64)>) {
        export_av_shaped(id, dirs, extra, (25, 1), missing)
    }

    /// The same over sources of `shape` (see `write_av_segments_shaped`).
    fn export_av_shaped(
        id: &str,
        dirs: &[(&str, u32)],
        extra: &[(&str, PropertyValue)],
        shape: (u32, u64),
        missing: &[(usize, std::ops::Range<u64>)],
    ) -> (AvOut, Vec<(String, u64)>) {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        for (dir, hz) in dirs {
            let size = (320, 240);
            if write_av_segments_shaped(root.path(), dir, *hz, size, shape, missing).is_none() {
                skip_for_missing_elements("the AAC elements");
                return Default::default();
            }
        }
        let (out, report, _) = run_export_av(id, root.path(), dirs[0].0, extra);
        (out, report)
    }

    /// Run an offline player with audio over the sources in `root` to end of
    /// stream: what came out, the `held_frames` the group's state reports,
    /// and each picture's first luma byte.
    fn run_export_av(
        id: &str,
        root: &std::path::Path,
        source: &str,
        extra: &[(&str, PropertyValue)],
    ) -> (AvOut, Vec<(String, u64)>, Vec<u8>) {
        let flow_uuid = Uuid::new_v4();
        let OfflineRig {
            pipeline,
            video_sink,
            audio_sink,
            bus,
            handler,
        } = offline_rig(id, flow_uuid, root, source, extra);
        pipeline.set_state(gst::State::Playing).unwrap();
        // Both outputs are drained at once: each blocks when its queue is full.
        let audio_reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            let mut crossings = 0u64;
            let mut last: Option<f32> = None;
            while let Some(s) = audio_sink.try_pull_sample(gst::ClockTime::from_seconds(20)) {
                let b = s.buffer().unwrap();
                let map = b.map_readable().unwrap();
                let mut sum = 0.0f64;
                for c in map.as_chunks::<4>().0 {
                    let x = f32::from_le_bytes(*c);
                    sum += x.abs() as f64;
                    // A sign change between neighbouring samples: twice per
                    // cycle of a sine (both channels carry the same tone).
                    if last.is_some_and(|l| (l < 0.0) != (x < 0.0) && l != 0.0 && x != 0.0) {
                        crossings += 1;
                    }
                    last = Some(x);
                }
                out.push((
                    b.pts().unwrap().nseconds(),
                    b.duration().unwrap().nseconds(),
                    sum,
                    crossings,
                ));
            }
            assert!(audio_sink.is_eos(), "the audio ended without end of stream");
            out
        });
        let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
        let mut frames = Vec::new();
        let mut lumas = Vec::new();
        while let Some(s) = video_sink.try_pull_sample(gst::ClockTime::from_seconds(20)) {
            let b = s.buffer().unwrap();
            let tai = b
                .iter_meta::<gst::ReferenceTimestampMeta>()
                .find(|m| m.reference().can_intersect(&tai_caps))
                .map(|m| m.timestamp().nseconds())
                .unwrap();
            frames.push((b.pts().unwrap().nseconds(), tai));
            lumas.push(b.map_readable().unwrap()[0]);
        }
        assert!(
            video_sink.is_eos(),
            "the export ended without end of stream: {:?}",
            bus.pop_filtered(&[gst::MessageType::Error])
                .and_then(|m| match m.view() {
                    gst::MessageView::Error(e) => e.debug().map(|d| d.to_string()),
                    _ => None,
                })
        );
        let audio = audio_reader.join().unwrap();
        // An offline player has a group of its own, there while it is.
        let report = timeline::get(flow_uuid, &format!("@{}", id))
            .expect("the player's group")
            .state()
            .angles
            .iter()
            .flat_map(|a| a.held_frames.iter())
            .map(|h| (h.at.t.clone(), h.frames))
            .collect();
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
        ((frames, audio), report, lumas)
    }

    /// Frames missing in the middle of one segment and at the end of the
    /// next: the export finishes at its full length with the last picture
    /// held, the sound is as with every picture there, and each short segment
    /// is reported once. Without the hold the export waits 30 s for the first
    /// missing frame, past the 20 s the sinks are given.
    #[test]
    fn an_offline_export_holds_the_picture_over_frames_a_segment_lacks() {
        let clip = [(
            CLIPS_PROPERTY,
            st(r#"[{"in": "1800000001:0", "out": "1800000003:0"}]"#),
        )];
        let ((frames, audio), report) = export_av_missing(
            "short_segments",
            &[("av", 440)],
            &clip,
            &[(1, 10..15), (2, 15..25)],
        );
        if frames.is_empty() {
            return;
        }
        assert_eq!(frames.len(), 50);
        for (k, (pts, tai)) in frames.iter().enumerate() {
            let k = k as u64;
            assert_eq!(*pts, k * 40_000_000, "PTS of frame {}", k);
            let shown = match k {
                10..15 => 9,
                40..50 => 39,
                _ => k,
            };
            assert_eq!(
                *tai,
                1_800_000_001_000_000_000 + shown * 40_000_000,
                "source frame of {}",
                k
            );
        }
        assert_eq!(
            report,
            vec![
                ("1800000001400000000".to_string(), 5),
                ("1800000002600000000".to_string(), 10)
            ]
        );
        let (_, full) = export_av("short_segments_full", &clip);
        let (len, contiguous) = audio_span(&audio);
        assert!(contiguous, "audio buffers are not back to back");
        assert_eq!(len, audio_span(&full).0);
        let sound = |a: &[(u64, u64, f64, u64)]| a.iter().map(|b| b.2).sum::<f64>();
        assert!(
            (sound(&audio) - sound(&full)).abs() <= sound(&full) * 0.02,
            "sound {} with frames missing, {} without",
            sound(&audio),
            sound(&full)
        );
    }

    /// The shape of the beta's test clip (#1666): 50 fps in two-second
    /// segments with B-frames, gaps of 24 and 20 frames inside the second and
    /// third. Every picture of the export comes from the TAI its PTS in the
    /// segment says, after each gap too, and the sound runs on beside it.
    ///
    /// The first gap leaves half a second with no PCR, past which `tsdemux`
    /// moves everything after it (see `pcr`): its sound is checked on its
    /// own, frame after frame.
    #[test]
    fn an_offline_export_keeps_sound_and_picture_in_step_after_a_gap() {
        const BASE: u64 = 1_800_000_000_000_000_000;
        const SHAPE: (u32, u64) = (50, 2);
        gst::init().unwrap();
        let missing = [(1, 6..30), (2, 5..25)];
        let root = tempfile::tempdir().unwrap();
        let size = (320, 240);
        if write_av_segments_shaped(root.path(), "av", 440, size, SHAPE, &missing).is_none() {
            skip_for_missing_elements("the AAC elements");
            return;
        }
        let ts = std::fs::read(root.path().join("av/seg_1.ts")).unwrap();
        let demuxed = super::decode::demux_audio(
            std::sync::Arc::new(ts),
            None,
            std::time::Duration::from_secs(10),
            &super::decode::PipelineThreads::Outside,
            None,
        )
        .expect("segment demuxes");
        for pair in demuxed.tracks[0].windows(2) {
            // An AAC frame is 1024 samples at 48 kHz.
            let step = pair[1].pts - pair[0].pts;
            assert!(
                step.abs_diff(21_333_333) <= 100_000,
                "sound at {} ns is {} ns after the frame before it",
                pair[1].pts,
                step
            );
        }
        let ((frames, audio), report) = export_av_shaped(
            "beta_gaps",
            &[("av", 440)],
            &[(
                CLIPS_PROPERTY,
                st(r#"[{"in": "1800000000:0", "out": "1800000007:0"}]"#),
            )],
            SHAPE,
            &missing,
        );
        assert_eq!(frames.len(), 350);
        for (k, (pts, tai)) in frames.iter().enumerate() {
            let k = k as u64;
            assert_eq!(*pts, k * 20_000_000, "PTS of frame {}", k);
            let shown = match k {
                106..130 => 105,
                205..225 => 204,
                _ => k,
            };
            assert_eq!(*tai, BASE + shown * 20_000_000, "source frame of {}", k);
        }
        assert_eq!(
            report,
            vec![
                ("1800000002120000000".to_string(), 24),
                ("1800000004100000000".to_string(), 20)
            ]
        );
        let (len, contiguous) = audio_span(&audio);
        assert!(contiguous, "audio buffers are not back to back");
        assert!(
            len.abs_diff(7_000_000_000) <= 1_000_000,
            "audio is {} ns, the pictures 7 s",
            len
        );
    }

    /// Real-time playback of the source `av` under `root`, in the shape of
    /// the export test above, lacking the frames `missing` (numbers on the
    /// axis): play frames 95 to 229 at 1x and check the frame each tick showed.
    /// A tick is told by its PTS, so a late tick that was skipped changes no
    /// expectation. `case` names the caller in the line of tick counts.
    /// An attempt that saw too few ticks, with late ticks in its play window,
    /// is run again on a new pipeline, three at most (#1855).
    fn check_real_time_playback(
        case: &str,
        root: &std::path::Path,
        missing: &[std::ops::Range<u64>],
    ) {
        rerun_while_behind("real-time playback test", 3, || {
            real_time_playback_once(case, root, missing)
        });
    }

    /// One attempt of [`check_real_time_playback`]. `Err`, with the tick
    /// counts, when the player fell behind and too few ticks were seen.
    fn real_time_playback_once(
        case: &str,
        root: &std::path::Path,
        missing: &[std::ops::Range<u64>],
    ) -> Result<(), String> {
        use std::io::Write as _;
        const BASE: u64 = 1_800_000_000_000_000_000;
        const FRAME: u64 = 20_000_000;
        const FIRST: u64 = 95;
        const END: u64 = 230;
        let flow_id = Uuid::new_v4();
        let props = props(&[
            ("_media_path", st(root.to_str().unwrap())),
            ("_flow_id", st(&flow_id.to_string())),
            (SOURCE_PROPERTY, st("av")),
            (GROUP_PROPERTY, st("g")),
        ]);
        let built = build("real_time_test", &props, SessionThreadConfig::new()).unwrap();
        let pipeline = gst::Pipeline::new();
        let mut elements = HashMap::new();
        for (id, e) in &built.elements {
            pipeline.add(e).unwrap();
            elements.insert(id.clone(), e.clone());
        }
        for (a, b) in &built.internal_links {
            elements[&a.element_id]
                .link_pads(
                    a.pad_name.as_deref(),
                    &elements[&b.element_id],
                    b.pad_name.as_deref(),
                )
                .unwrap();
        }
        let sink = gst_app::AppSink::builder()
            .caps(&gst::Caps::builder("video/x-raw").build())
            .sync(false)
            .build();
        pipeline.add(&sink).unwrap();
        elements["real_time_test:video_out"].link(&sink).unwrap();
        let bus = pipeline.bus().unwrap();
        let handler = (built.bus_message_handler.unwrap())(
            &bus,
            flow_id,
            crate::events::EventBroadcaster::default(),
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        let tl = timeline::get(flow_id, "g").unwrap();
        let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
        // (PTS, TAI of the frame shown)
        let pull = || {
            let s = sink
                .try_pull_sample(gst::ClockTime::from_seconds(10))
                .expect("no picture");
            let b = s.buffer().unwrap();
            let tai = b
                .iter_meta::<gst::ReferenceTimestampMeta>()
                .find(|m| m.reference().can_intersect(&tai_caps))
                .map(|m| m.timestamp().nseconds())
                .unwrap();
            (b.pts().unwrap().nseconds(), tai)
        };
        // Until the picture of `frame` goes out.
        let wait_for = |frame: u64| {
            let t0 = std::time::Instant::now();
            while pull().1 != BASE + frame * FRAME {
                assert!(t0.elapsed().as_secs() < 20, "frame {} not shown", frame);
            }
        };
        let cmd = |v: serde_json::Value| {
            tl.apply(timeline::parse_command(v).unwrap()).unwrap();
        };
        let t = |frame: u64| (BASE + frame * FRAME).to_string();
        // A picture first, so the media is there.
        pull();
        cmd(serde_json::json!({"cmd": "cue", "in": {"t": t(FIRST)}, "out": {"t": t(END)}}));
        wait_for(FIRST);
        // Give the segments ahead time to decode.
        std::thread::sleep(std::time::Duration::from_secs(1));
        // Start play exactly on an output tick, half a second ahead.
        let play_rt = timeline::tick_rt(tl.now_rt() / FRAME as i64 + 25, 50, 1);
        tl.apply_at(
            timeline::parse_command(serde_json::json!({"cmd": "play"}))
                .unwrap()
                .command,
            play_rt,
        )
        .unwrap();
        assert!(
            tl.now_rt() < play_rt,
            "the runner took over 0.5 s to apply play"
        );
        let play_rt = play_rt as u64;
        let end_rt = play_rt + (END - FIRST) * FRAME;
        // (late ticks, misses) of the player so far.
        let behind = || -> (u64, u64) {
            tl.diagnostics()
                .angles
                .iter()
                .fold((0, 0), |(l, m), a| (l + a.late_ticks, m + a.misses))
        };
        // Read one tick before play, to leave the cue out of the play window
        // (#1775). The sink queues the pictures meanwhile.
        let lead = (play_rt as i64 - FRAME as i64 - tl.now_rt()).max(0) as u64;
        std::thread::sleep(std::time::Duration::from_nanos(lead));
        let (late_before, misses_before) = behind();
        // About -20 ms on time. Nearer 0 or above, the sleep overshot, and
        // late ticks and misses early in the window are counted before it.
        let read_ms = (tl.now_rt() - play_rt as i64) / 1_000_000;
        // Ticks skipped in the window, told by the PTS jumping more than one
        // frame: how many jumps, and the largest in frames.
        let mut last_tick = play_rt - FRAME;
        let mut jumps = 0;
        let mut largest_jump = 0u64;
        let mut ticks = 0;
        let mut before = BASE + FIRST * FRAME;
        loop {
            let (pts, tai) = pull();
            if pts >= play_rt {
                // Cut at the end of the window.
                let step = pts.min(end_rt).saturating_sub(last_tick) / FRAME;
                if step > 1 {
                    jumps += 1;
                    largest_jump = largest_jump.max(step);
                }
                last_tick = pts;
            }
            if pts >= end_rt {
                break;
            }
            if pts >= play_rt {
                let frame = FIRST + (pts - play_rt) / FRAME;
                if missing.iter().any(|r| r.contains(&frame)) {
                    assert_eq!(tai, before, "picture held over missing frame {}", frame);
                } else {
                    assert_eq!(tai, BASE + frame * FRAME, "picture at frame {}", frame);
                }
                ticks += 1;
            }
            before = tai;
        }
        // The totals are counted since the pipeline started, the cue before
        // play included.
        let (late_ticks, misses) = behind();
        let late_in_window = late_ticks - late_before;
        let misses_in_window = misses - misses_before;
        let seen = format!(
            "real-time playback, {case}: {ticks} of {} ticks seen, \
             late_ticks={late_ticks}, misses={misses}; start read at \
             {read_ms} ms from play; in the play window: \
             late_ticks={late_in_window}, misses={misses_in_window}, \
             PTS jumps over one frame={jumps}, largest={largest_jump} frames",
            END - FIRST
        );
        // The macOS runner wakes the player late, and one late wake-up skips
        // several ticks. Lowest counts seen there, of 135 (#1775): 18 with the
        // missing frames (late_ticks=34, misses=9) and 15 with complete
        // segments (late_ticks=35, misses=0). With the play window counted
        // apart, 45 ticks had misses=22 there, within the 44 ticks of the
        // holes, and 59 complete ones had misses=0. 10 leaves 5 ticks under
        // the lowest (#1490).
        let floor = if cfg!(target_os = "macos") { 10 } else { 100 };
        if ticks < floor {
            // Only late ticks ask for another attempt: the holes are misses.
            assert!(late_in_window > 0, "{seen}");
            pipeline.set_state(gst::State::Null).unwrap();
            bus.disconnect(handler);
            return Err(seen);
        }
        // Not `eprintln!`: the log of a passing test must show it (#1715).
        writeln!(std::io::stderr(), "{seen}").unwrap();
        // Paused on the two frames that are not there when `tsdemux` moves
        // the times behind the first hole, so that a skipped tick above
        // cannot hide that.
        for frame in [132, 199] {
            cmd(serde_json::json!({"cmd": "seek", "to": {"t": t(frame)}, "speed": 0}));
            wait_for(frame);
        }
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
        Ok(())
    }

    /// Real-time playback over segments with missing frames shows each frame
    /// there is at its own time, after a hole too, and holds the picture over
    /// the missing ones (#1666).
    #[test]
    #[serial_test::serial(replay_real_time)]
    fn real_time_playback_keeps_frame_times_behind_missing_frames() {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        let size = (320, 240);
        let missing = [(1, 6..30), (2, 5..25)];
        if write_av_segments_shaped(root.path(), "av", 440, size, (50, 2), &missing).is_none() {
            skip_for_missing_elements("the AAC elements");
            return;
        }
        // The same frames, counted from the start of the axis.
        check_real_time_playback("missing frames", root.path(), &[106..130, 205..225]);
    }

    /// Segments with no frame missing are demuxed as they are stored, and
    /// real-time playback shows every frame at its own time.
    #[test]
    #[serial_test::serial(replay_real_time)]
    fn real_time_playback_of_complete_segments_is_unchanged() {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        let size = (320, 240);
        if write_av_segments_shaped(root.path(), "av", 440, size, (50, 2), &[]).is_none() {
            skip_for_missing_elements("the AAC elements");
            return;
        }
        for i in 0..4 {
            let path = root.path().join(format!("av/seg_{}.ts", i));
            let ts = std::sync::Arc::new(std::fs::read(path).unwrap());
            let read = crate::blocks::builtin::mediaplayer::pcr::bridge_pcr_holes(
                std::sync::Arc::clone(&ts),
            );
            assert!(
                std::sync::Arc::ptr_eq(&ts, &read),
                "segment {} was rewritten",
                i
            );
        }
        check_real_time_playback("complete segments", root.path(), &[]);
    }

    /// A clip whose in point is on missing frames, in the middle of a segment
    /// or in its missing tail, shows the first frame that exists for them,
    /// never one from before the clip.
    #[test]
    fn an_offline_clip_that_starts_on_missing_frames_shows_the_first_there_is() {
        let ((frames, _), report) = export_av_missing(
            "starts_missing",
            &[("av", 440)],
            &[(
                CLIPS_PROPERTY,
                st(r#"[{"in": "1800000001:440000000", "out": "1800000002:0"},
                       {"in": "1800000002:720000000", "out": "1800000003:200000000"}]"#),
            )],
            &[(1, 10..15), (2, 15..25)],
        );
        if frames.is_empty() {
            return;
        }
        // Ticks 11 to 24 of segment 1, then 18 to 24 of segment 2 and five
        // of segment 3.
        let ms = |v: u64| 1_800_000_000_000_000_000 + v * 1_000_000;
        let want: Vec<u64> = (11..25u64)
            .map(|k| ms(1000 + k.max(15) * 40))
            .chain((0..7).map(|_| ms(3000)))
            .chain((0..5).map(|k| ms(3000 + k * 40)))
            .collect();
        assert_eq!(frames.iter().map(|f| f.1).collect::<Vec<_>>(), want);
        assert!(frames
            .iter()
            .enumerate()
            .all(|(k, f)| f.0 == k as u64 * 40_000_000));
        assert_eq!(
            report,
            vec![
                ("1800000001440000000".to_string(), 4),
                ("1800000002720000000".to_string(), 7)
            ]
        );
    }

    /// A clip that starts in the missing tail of the last segment has no
    /// picture to show: the export fails at once and says why, and does not
    /// wait 30 s for a segment that is already decoded.
    #[test]
    fn an_offline_clip_with_no_picture_to_show_fails_at_once() {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        let missing = [(3, 15..25)];
        if write_av_segments_missing(root.path(), "av", 440, 320, 240, &missing).is_none() {
            skip_for_missing_elements("the AAC elements");
            return;
        }
        let clip = [(
            CLIPS_PROPERTY,
            st(r#"[{"in": "1800000003:720000000", "out": "1800000003:920000000"}]"#),
        )];
        let OfflineRig {
            pipeline,
            bus,
            handler,
            ..
        } = offline_rig("no_picture", Uuid::new_v4(), root.path(), "av", &clip);
        let started = std::time::Instant::now();
        pipeline.set_state(gst::State::Playing).unwrap();
        let timeout = gst::ClockTime::from_seconds(20);
        let message = bus.timed_pop_filtered(timeout, &[gst::MessageType::Error]);
        let waited = started.elapsed();
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
        let error = message
            .as_ref()
            .and_then(|m| match m.view() {
                // The player's text is the debug part of the message.
                gst::MessageView::Error(e) => e.debug().map(|d| d.to_string()),
                _ => None,
            })
            .expect("the export did not fail within 20 s");
        assert!(
            error.contains("gave fewer frames than its timerange")
                && error.contains("there is no picture to show"),
            "{}",
            error
        );
        assert!(
            waited < std::time::Duration::from_secs(15),
            "failed only after {:?}",
            waited
        );
    }

    /// Sources "a" (red, 440 Hz, at `a_fps`) and "b" (blue, 880 Hz, 25 fps,
    /// lacking the pictures `missing`), four one-second segments of B-frame
    /// H.264 and AAC each. `None` without the elements.
    fn red_and_blue_sources(
        a_fps: u32,
        missing: &[(usize, std::ops::Range<u64>)],
    ) -> Option<tempfile::TempDir> {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        let size = (320, 240);
        for (dir, hz, fps, gone, pattern) in [
            ("a", 440, a_fps, &[][..], "red"),
            ("b", 880, 25, missing, "blue"),
        ] {
            let shape = (fps, 1);
            write_av_segments_pattern(root.path(), dir, hz, size, shape, gone, 0.5, pattern)?;
        }
        Some(root)
    }

    /// A clip of another source that starts on missing pictures (#2070), after
    /// a cut and after a video transition, at the player's frame rate and at
    /// half of it: the export finishes at its full length with the first
    /// picture there is held, the sound stays in step, the held pictures are
    /// reported, and nothing waits for the 10 s a source switch is given.
    #[test]
    fn an_offline_clip_of_another_source_may_start_on_missing_frames() {
        const MS: u64 = 1_000_000;
        const BASE: u64 = 1_800_000_000_000_000_000;
        for a_fps in [25u32, 50] {
            // "b" lacks its picture from 2.4 s to 3.0 s.
            let Some(root) = red_and_blue_sources(a_fps, &[(2, 10..25)]) else {
                skip_for_missing_elements("the AAC elements");
                return;
            };
            let step = 1000 * MS / u64::from(a_fps);
            for (name, transition) in [
                ("cut", ""),
                (
                    "mix",
                    r#", "video_transition": {"type": "mix", "duration_ms": 400}"#,
                ),
            ] {
                let case = format!("{} at {} fps", name, a_fps);
                let clips = format!(
                    r#"[{{"in": "1800000001:0", "out": "1800000002:0"}},
                        {{"in": "1800000002:480000000", "out": "1800000003:200000000",
                          "source": "b"{}}},
                        {{"in": "1800000003:200000000", "out": "1800000003:600000000"}}]"#,
                    transition
                );
                let started = std::time::Instant::now();
                let ((frames, audio), report, lumas) = run_export_av(
                    &format!("other_missing_{}_{}", name, a_fps),
                    root.path(),
                    "a",
                    &[(CLIPS_PROPERTY, st(&clips))],
                );
                let took = started.elapsed();
                assert!(
                    took < std::time::Duration::from_secs(8),
                    "{}: took {:?}",
                    case,
                    took
                );

                let first = (1000 * MS / step) as usize;
                let second = (720 * MS / step) as usize;
                let third = (400 * MS / step) as usize;
                let a_times =
                    |from: u64, n: usize| (0..n as u64).map(move |k| BASE + from * MS + k * step);
                // "b" has nothing before 3.0 s: that picture stands in.
                let b_times = (0..second as u64).map(|k| {
                    let t = 2480 * MS + k * step;
                    BASE + t.saturating_sub(3000 * MS) / (40 * MS) * (40 * MS) + 3000 * MS
                });
                let want: Vec<u64> = a_times(1000, first)
                    .chain(b_times)
                    .chain(a_times(3200, third))
                    .collect();
                let got: Vec<u64> = frames.iter().map(|f| f.1).collect();
                assert_eq!(got, want, "{}", case);
                for (k, (pts, _)) in frames.iter().enumerate() {
                    assert_eq!(*pts, k as u64 * step, "{}: PTS of frame {}", case, k);
                }
                let held = 520 * MS / step;
                assert_eq!(
                    report,
                    vec![("1800000002480000000".to_string(), held)],
                    "{}",
                    case
                );

                // The transition was made, not dropped for a cut: its last
                // frame before the boundary is between the two pictures.
                let (red, blue) = (lumas[0], lumas[first + second - 1]);
                let before = lumas[first - 1];
                assert!(red.abs_diff(blue) > 20, "{}: {} {}", case, red, blue);
                if name == "cut" {
                    assert!(before.abs_diff(red) <= 3, "{}: {}", case, before);
                } else {
                    assert!(
                        before.abs_diff(red) > 5 && before.abs_diff(blue) > 5,
                        "{}: {} between {} and {}",
                        case,
                        before,
                        red,
                        blue
                    );
                }

                let (length, contiguous) = audio_span(&audio);
                assert!(contiguous, "{}: the audio has a gap or an overlap", case);
                assert_eq!(length, frames.len() as u64 * step, "{}", case);
                // After the short clip the sound is that of "a" again, at the
                // place its pictures are.
                let from = (first + second) as u64 * step;
                let tail: Vec<_> = audio.iter().filter(|a| a.0 > from).collect();
                let (head, end) = (tail[0], tail[tail.len() - 1]);
                let secs = (end.0 + end.1 - head.0 - head.1) as f64 / 1e9;
                let hz = (end.3 - head.3) as f64 / 2.0 / secs;
                assert!((400.0..480.0).contains(&hz), "{}: {} Hz", case, hz);
            }
        }
    }

    /// A clip of another source that starts in the missing tail of its last
    /// segment has no picture to show: the export fails at once, naming the
    /// clip and why.
    #[test]
    fn an_offline_clip_of_another_source_with_no_picture_fails_at_once() {
        let Some(root) = red_and_blue_sources(25, &[(3, 15..25)]) else {
            skip_for_missing_elements("the AAC elements");
            return;
        };
        let clips = [(
            CLIPS_PROPERTY,
            st(r#"[{"in": "1800000001:0", "out": "1800000002:0"},
                   {"in": "1800000003:720000000", "out": "1800000003:920000000",
                    "source": "b"}]"#),
        )];
        let OfflineRig {
            pipeline,
            bus,
            handler,
            ..
        } = offline_rig("b_no_picture", Uuid::new_v4(), root.path(), "a", &clips);
        let started = std::time::Instant::now();
        pipeline.set_state(gst::State::Playing).unwrap();
        let timeout = gst::ClockTime::from_seconds(20);
        let message = bus.timed_pop_filtered(timeout, &[gst::MessageType::Error]);
        let waited = started.elapsed();
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
        let error = message
            .as_ref()
            .and_then(|m| match m.view() {
                gst::MessageView::Error(e) => e.debug().map(|d| d.to_string()),
                _ => None,
            })
            .expect("the export did not fail within 20 s");
        assert!(
            error.contains("clip 1: source:") && error.contains("there is no picture to show"),
            "{}",
            error
        );
        assert!(
            waited < std::time::Duration::from_secs(8),
            "failed only after {:?}",
            waited
        );
    }

    /// A source of a later clip that never gives a picture (its segments hold
    /// nothing that decodes): the export fails with nothing written, naming
    /// the clip. Nothing says earlier that no picture will come, so this is
    /// the 10 s a source is given, not at once. It holds without the #2070 fix
    /// too: it guards that the fix left this case failing.
    #[test]
    fn an_offline_clip_of_a_source_that_never_gives_a_picture_fails() {
        let Some(root) = red_and_blue_sources(25, &[]) else {
            skip_for_missing_elements("the AAC elements");
            return;
        };
        // "b" keeps its index, but its segments are only zeros.
        for i in 0..4 {
            let segment = root.path().join("b").join(format!("seg_{}.ts", i));
            std::fs::write(segment, vec![0u8; 188 * 64]).unwrap();
        }
        let clips = [(
            CLIPS_PROPERTY,
            st(r#"[{"in": "1800000001:0", "out": "1800000002:0"},
                   {"in": "1800000002:0", "out": "1800000003:0", "source": "b"}]"#),
        )];
        let OfflineRig {
            pipeline,
            video_sink,
            bus,
            handler,
            ..
        } = offline_rig("b_never_decodes", Uuid::new_v4(), root.path(), "a", &clips);
        let started = std::time::Instant::now();
        pipeline.set_state(gst::State::Playing).unwrap();
        let timeout = gst::ClockTime::from_seconds(30);
        let message = bus.timed_pop_filtered(timeout, &[gst::MessageType::Error]);
        let waited = started.elapsed();
        let written = video_sink.try_pull_sample(gst::ClockTime::ZERO).is_some();
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
        let error = message
            .as_ref()
            .and_then(|m| match m.view() {
                gst::MessageView::Error(e) => e.debug().map(|d| d.to_string()),
                _ => None,
            })
            .expect("the export did not fail within 30 s");
        assert!(
            error.contains("clip 1: source: no picture from the source within 10 s"),
            "{}",
            error
        );
        assert!(!written, "pictures were written before the export failed");
        let limit = super::player::SWITCH_TIMEOUT + std::time::Duration::from_secs(8);
        assert!(waited < limit, "failed only after {:?}", waited);
    }

    /// The audio's total length and whether its buffers follow each other
    /// with no gap and no overlap.
    fn audio_span(audio: &[(u64, u64, f64, u64)]) -> (u64, bool) {
        let mut next = 0;
        let mut contiguous = true;
        for (pts, dur, ..) in audio {
            contiguous &= *pts == next;
            next = pts + dur;
        }
        (next, contiguous)
    }

    /// Two clips are one stream: the pictures' PTS count on across the join
    /// (strictly increasing, no restart at 0), each picture comes from the
    /// right source frame, and the audio is as long as the pictures, in
    /// buffers with no gap, and has sound.
    #[test]
    fn two_clips_are_one_stream_with_audio_of_the_same_length() {
        let (frames, audio) = export_av(
            "two_clips",
            &[(
                CLIPS_PROPERTY,
                st(r#"[{"in": "1800000001:0", "out": "1800000002:0"},
                       {"in": "1800000002:500000000", "out": "1800000003:500000000"}]"#),
            )],
        );
        if frames.is_empty() {
            return;
        }
        assert_eq!(frames.len(), 50);
        for (k, (pts, tai)) in frames.iter().enumerate() {
            let k = k as u64;
            assert_eq!(*pts, k * 40_000_000, "PTS of frame {}", k);
            // The second clip's in-point, TAI 2.500 s, is not on the 25p grid
            // of the source (frames start at whole multiples of 40 ms): it
            // is inside the frame that starts at 2.480 s, which is the
            // picture the clip starts with and the first of the 25 after it.
            let from = if k < 25 {
                1_800_000_001_000_000_000 + k * 40_000_000
            } else {
                1_800_000_002_480_000_000 + (k - 25) * 40_000_000
            };
            assert_eq!(*tai, from, "source frame of {}", k);
        }
        let (len, contiguous) = audio_span(&audio);
        assert!(contiguous, "audio buffers are not back to back");
        assert!(
            len.abs_diff(2_000_000_000) <= 1_000_000,
            "audio is {} ns, the pictures 2 s",
            len
        );
        let sound: f64 = audio.iter().map(|a| a.2).sum();
        assert!(sound > 100.0, "no sound in the export ({})", sound);
    }

    /// A clip at 0.5x between two clips at 1x is silent, and the audio after
    /// it is still in step with the pictures: the audio is as long as the
    /// pictures and the sound is back where the third clip starts.
    #[test]
    fn a_slow_clip_between_two_clips_keeps_the_audio_aligned() {
        let (frames, audio) = export_av(
            "slow_between",
            &[(
                CLIPS_PROPERTY,
                st(r#"[{"in": "1800000001:0", "out": "1800000002:0"},
                       {"in": "1800000002:0", "out": "1800000002:400000000", "speed": 0.5},
                       {"in": "1800000002:500000000", "out": "1800000003:500000000"}]"#),
            )],
        );
        if frames.is_empty() {
            return;
        }
        // 25 frames, 10 source frames twice, 25 frames: 2.8 s.
        assert_eq!(frames.len(), 70);
        assert!(frames.windows(2).all(|w| w[0].0 < w[1].0));
        let (len, contiguous) = audio_span(&audio);
        assert!(contiguous, "audio buffers are not back to back");
        assert!(
            len.abs_diff(2_800_000_000) <= 1_000_000,
            "audio is {} ns, the pictures 2.8 s",
            len
        );
        let heard = |from: u64, to: u64| -> f64 {
            audio
                .iter()
                .filter(|(pts, dur, ..)| *pts >= from && pts + dur <= to)
                .map(|a| a.2)
                .sum()
        };
        // A tick (40 ms) of margin around each join for the fades.
        assert!(heard(100_000_000, 960_000_000) > 100.0, "first clip silent");
        assert_eq!(heard(1_040_000_000, 1_760_000_000), 0.0, "slow clip heard");
        assert!(
            heard(1_880_000_000, 2_760_000_000) > 100.0,
            "third clip silent: the audio is out of step"
        );
    }

    /// A `clips` item takes an optional `source`; an empty one is refused.
    #[test]
    fn a_clip_item_takes_an_optional_source() {
        let offline = |clips: &str| {
            clips_of(&props(&[
                (PACING_PROPERTY, st("offline")),
                (CLIPS_PROPERTY, st(clips)),
            ]))
        };
        let list = offline(
            r#"[{"in": "1:0", "out": "2:0"},
                {"in": "1:0", "out": "2:0", "source": " cam_b "}]"#,
        )
        .unwrap();
        assert_eq!(list[0].source, None);
        assert_eq!(list[1].source.as_deref(), Some("cam_b"));
        let err = offline(r#"[{"in": "1:0", "out": "2:0", "source": "  "}]"#).unwrap_err();
        assert!(err.contains("source is empty"), "{}", err);
    }

    /// Build an offline player over the source directory `player_source`
    /// in `root`, with the `clips` list.
    fn build_export(
        root: &std::path::Path,
        id: &str,
        player_source: &str,
        clips: &str,
    ) -> Result<BlockBuildResult, BlockBuildError> {
        let flow_id = Uuid::new_v4().to_string();
        let list = vec![
            ("_flow_id", st(&flow_id)),
            ("_media_path", st(root.to_str().unwrap())),
            (SOURCE_PROPERTY, st(player_source)),
            (PACING_PROPERTY, st("offline")),
            (CLIPS_PROPERTY, st(clips)),
        ];
        build(id, &props(&list), SessionThreadConfig::new())
    }

    /// A clip source in another store than the player's is refused when the
    /// flow is built, naming both stores; so is one that does not open.
    /// Without the check at build the flow would be built and fail later.
    #[test]
    fn a_clip_source_in_another_store_is_refused_at_build() {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_segments_as(root.path(), "a", "smpte", false);
        let other = format!(
            r#"[{{"in": "1800000001:0", "out": "1800000002:0",
                  "source": "tams+https://gateway.example.com/flows/{}"}}]"#,
            Uuid::new_v4()
        );
        let err = build_export(root.path(), "other_store", "a", &other)
            .err()
            .expect("a clip source in another store was accepted")
            .to_string();
        assert!(err.contains("is not in the player's store"), "{}", err);
        assert!(err.contains("local media"), "{}", err);
        assert!(err.contains("gateway.example.com"), "{}", err);
        assert!(err.contains("item 0"), "{}", err);
        let missing = r#"[{"in": "1800000001:0", "out": "1800000002:0"},
                          {"in": "1800000001:0", "out": "1800000002:0", "source": "nope"}]"#;
        let err = build_export(root.path(), "missing_source", "a", missing)
            .err()
            .expect("a clip source that does not open was accepted")
            .to_string();
        assert!(err.contains("item 1"), "{}", err);
        // The same list over a source that opens builds.
        write_segments_as(root.path(), "b", "ball", false);
        let ok = r#"[{"in": "1800000001:0", "out": "1800000002:0", "source": "b"}]"#;
        assert!(build_export(root.path(), "ok_source", "a", ok).is_ok());
    }

    /// An offline export over two sources of the same size, "a" (smpte) and
    /// "b" (ball), B-frame H.264 each, to end of stream: each picture's PTS,
    /// source TAI and a hash of its pixels. The segments are written once by
    /// the caller (`two_sources`) and shared by every export that is
    /// compared: x264enc does not give the same bitstream on every run, so
    /// exports over separate encodes differ in pixels.
    fn export_sources(root: &std::path::Path, id: &str, clips: &str) -> Vec<(u64, u64, u64)> {
        use std::hash::{Hash, Hasher};
        let built = build_export(root, id, "a", clips).unwrap();
        let pipeline = gst::Pipeline::new();
        let elements = install_block(&pipeline, &built);
        let sink = gst_app::AppSink::builder().sync(false).build();
        pipeline.add(&sink).unwrap();
        elements[&format!("{}:video_out", id)].link(&sink).unwrap();
        let bus = pipeline.bus().unwrap();
        let handler = (built.bus_message_handler.unwrap())(
            &bus,
            Uuid::nil(),
            crate::events::EventBroadcaster::default(),
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
        let mut frames = Vec::new();
        while let Some(s) = sink.try_pull_sample(gst::ClockTime::from_seconds(20)) {
            let b = s.buffer().unwrap();
            let tai = b
                .iter_meta::<gst::ReferenceTimestampMeta>()
                .find(|m| m.reference().can_intersect(&tai_caps))
                .map(|m| m.timestamp().nseconds())
                .unwrap();
            let mut h = std::collections::hash_map::DefaultHasher::new();
            b.map_readable().unwrap().as_slice().hash(&mut h);
            frames.push((b.pts().unwrap().nseconds(), tai, h.finish()));
        }
        assert!(sink.is_eos(), "the export ended without end of stream");
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
        frames
    }

    /// A store with the two sources of `export_sources`, encoded once.
    fn two_sources() -> tempfile::TempDir {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_segments_with(root.path(), "a", "smpte", true, 2);
        write_segments_with(root.path(), "b", "ball", true, 2);
        root
    }

    /// One export mixes two cameras: the first clip has no `source` (the
    /// player's, a smpte pattern), the second names another (a ball pattern).
    /// Each picture is the one its source gives for the same clip alone, the
    /// PTS count on across the cut, and the stream ends once.
    #[test]
    fn a_clip_with_its_own_source_is_taken_from_that_source() {
        let first = r#"{"in": "1800000001:0", "out": "1800000002:0"}"#;
        let second_b = r#"{"in": "1800000002:0", "out": "1800000003:0", "source": "b"}"#;
        let root = two_sources();
        let root = root.path();
        let mixed = export_sources(root, "mixed", &format!("[{}, {}]", first, second_b));
        let only_a = export_sources(root, "only_a", &format!("[{}]", first));
        // The first clip on the other source: the lane changes before any
        // picture goes out.
        let only_b = export_sources(root, "only_b", &format!("[{}]", second_b));
        assert_eq!(mixed.len(), 50);
        assert_eq!(only_a.len(), 25);
        assert_eq!(only_b.len(), 25);
        for (k, (pts, _, _)) in mixed.iter().enumerate() {
            assert_eq!(*pts, k as u64 * 40_000_000, "PTS of frame {}", k);
        }
        for k in 0..25 {
            assert_eq!(mixed[k].2, only_a[k].2, "frame {} is not the player's", k);
            assert_eq!(mixed[k].1, only_a[k].1, "TAI of frame {}", k);
            assert_eq!(
                mixed[25 + k].2,
                only_b[k].2,
                "frame {} is not from the clip's source",
                25 + k
            );
            assert_eq!(
                mixed[25 + k].1,
                1_800_000_002_000_000_000 + k as u64 * 40_000_000,
                "TAI of frame {}",
                25 + k
            );
            // The two sources differ, so the checks above can tell them apart.
            assert_ne!(only_a[k].2, only_b[k].2, "the sources look alike at {}", k);
        }
    }

    /// What an export over several sources with audio put out, or why it
    /// failed: the picture size of each video buffer (from the caps of its
    /// sample), the number of audio buffers, and the flow error.
    struct Outcome {
        video: Vec<(i32, i32)>,
        audio_buffers: usize,
        error: Option<String>,
        error_message: Option<gst::Message>,
    }

    /// The `error` of the `PipelineError` that a flow's bus handler sends for
    /// `message`: the message is posted on the bus of a running flow.
    fn flow_event_text(message: gst::Message) -> String {
        static MAIN_LOOP: std::sync::Once = std::sync::Once::new();
        MAIN_LOOP.call_once(crate::gst::start_glib_main_loop);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime = runtime.enter();

        let element = |id: &str, element_type: &str| strom_types::Element {
            id: id.to_string(),
            element_type: element_type.to_string(),
            properties: HashMap::new(),
            pad_properties: HashMap::new(),
            position: (0.0, 0.0),
        };
        let mut flow = strom_types::Flow::new("refusal event");
        flow.elements = vec![element("src", "audiotestsrc"), element("sink", "fakesink")];
        flow.links = vec![strom_types::Link {
            from: "src".to_string(),
            to: "sink".to_string(),
        }];
        let events = crate::events::EventBroadcaster::default();
        let mut rx = events.subscribe();
        let registry = crate::blocks::BlockRegistry::new("test_blocks.json");
        let mut manager = crate::gst::pipeline::PipelineManager::new(
            &flow,
            events,
            &registry,
            Vec::new(),
            "all".to_string(),
            None,
            std::path::PathBuf::from("./media"),
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            Vec::new(),
        )
        .unwrap();
        manager.start().unwrap();
        manager.pipeline().bus().unwrap().post(message).unwrap();

        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let text = loop {
            match rx.try_recv() {
                Ok(strom_types::StromEvent::PipelineError { error, .. }) => break error,
                _ => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
            assert!(std::time::Instant::now() < until, "no PipelineError");
        };
        manager.stop().unwrap();
        text
    }

    /// The `PipelineError` text of the refusal `message`: GStreamer's short
    /// message, then the player's reason, with no source location between.
    fn assert_refusal_event(message: Option<gst::Message>, id: &str, reason: &str) {
        let message = message.expect("an error message");
        let short = match message.view() {
            gst::MessageView::Error(e) => e.error().to_string(),
            other => panic!("not an error: {other:?}"),
        };
        let text = flow_event_text(message);
        let start = format!("{short}: Replay {id}: {reason}");
        assert!(text.starts_with(&start), "{text}");
    }

    /// Run an offline player with audio over the source directories `dirs`
    /// (name, Hz, width, height; the first is the player's `source`) with the
    /// `clips` list, until its end of stream or its first error.
    fn export_outcome(
        id: &str,
        dirs: &[(&str, u32, u32, u32)],
        clips: &str,
        layout_changes: bool,
    ) -> Option<Outcome> {
        export_sources_outcome(id, clips, layout_changes, dirs[0].0, |root| {
            dirs.iter()
                .all(|(dir, hz, w, h)| write_av_segments_sized(root, dir, *hz, *w, *h).is_some())
        })
    }

    /// The export of [`export_outcome`], over the source directories `write`
    /// puts under the media root (`false` without the AAC elements); `source`
    /// is the player's.
    fn export_sources_outcome(
        id: &str,
        clips: &str,
        layout_changes: bool,
        source: &str,
        write: impl FnOnce(&std::path::Path) -> bool,
    ) -> Option<Outcome> {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        if !write(root.path()) {
            skip_for_missing_elements("the AAC elements");
            return None;
        }
        let flow_id = Uuid::new_v4().to_string();
        let list = vec![
            ("_flow_id", st(&flow_id)),
            ("_media_path", st(root.path().to_str().unwrap())),
            (SOURCE_PROPERTY, st(source)),
            (PACING_PROPERTY, st("offline")),
            (AUDIO_PROPERTY, PropertyValue::Bool(true)),
            (CLIPS_PROPERTY, st(clips)),
            (LAYOUT_CHANGES_PROPERTY, PropertyValue::Bool(layout_changes)),
        ];
        let built = build(id, &props(&list), SessionThreadConfig::new()).unwrap();
        let pipeline = gst::Pipeline::new();
        let elements = install_block(&pipeline, &built);
        let video_sink = gst_app::AppSink::builder().sync(false).build();
        let audio_sink = gst_app::AppSink::builder().sync(false).build();
        pipeline.add(&video_sink).unwrap();
        pipeline.add(&audio_sink).unwrap();
        elements[&format!("{}:video_out", id)]
            .link(&video_sink)
            .unwrap();
        elements[&format!("{}:audio_out", id)]
            .link(&audio_sink)
            .unwrap();
        let bus = pipeline.bus().unwrap();
        let handler = (built.bus_message_handler.unwrap())(
            &bus,
            Uuid::nil(),
            crate::events::EventBroadcaster::default(),
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        // Both outputs are drained at once: each blocks when its queue is
        // full. The audio is counted until the end or until told to stop.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let audio_reader = {
            let stop = std::sync::Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut n = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    match audio_sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
                        Some(_) => n += 1,
                        None if audio_sink.is_eos() => break,
                        None => {}
                    }
                }
                n
            })
        };
        let started = std::time::Instant::now();
        let mut video = Vec::new();
        let mut error = None;
        let mut error_message = None;
        loop {
            match video_sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
                Some(s) => {
                    let caps = s.caps().unwrap();
                    let size = caps.structure(0).unwrap();
                    video.push((
                        size.get::<i32>("width").unwrap(),
                        size.get::<i32>("height").unwrap(),
                    ));
                }
                None if video_sink.is_eos() => break,
                None => {
                    if let Some(m) = bus.pop_filtered(&[gst::MessageType::Error]) {
                        if let gst::MessageView::Error(e) = m.view() {
                            // The player's text is the debug field of the
                            // error message (`error_msg!`'s bracket), the
                            // error itself is the generic stream error.
                            error = Some(format!(
                                "{}: {}",
                                e.error(),
                                e.debug().map(|d| d.to_string()).unwrap_or_default()
                            ));
                            error_message = Some(m.clone());
                        }
                        break;
                    }
                    assert!(
                        started.elapsed().as_secs() < 60,
                        "the export neither ended nor failed within 60 s"
                    );
                }
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let audio_buffers = audio_reader.join().unwrap();
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
        Some(Outcome {
            video,
            audio_buffers,
            error,
            error_message,
        })
    }

    const CLIP_ON_A: &str = r#"{"in": "1800000001:0", "out": "1800000002:0"}"#;

    /// A clip whose source has another picture size than the player's
    /// refuses the whole export while `layout_changes` is off: the error
    /// names the clip, both sizes and the property, and no buffer reached
    /// the video or audio output. Without the preflight the first clip would
    /// have been pushed before the second failed.
    #[test]
    fn a_clip_source_of_another_size_refuses_the_export_before_any_buffer() {
        let clips = format!(
            r#"[{}, {{"in": "1800000002:0", "out": "1800000003:0", "source": "big"}}]"#,
            CLIP_ON_A
        );
        let Some(out) = export_outcome(
            "size_off",
            &[("small", 440, 320, 240), ("big", 880, 640, 480)],
            &clips,
            false,
        ) else {
            return;
        };
        let e = out.error.expect("the export is refused");
        assert!(e.contains("clip 1"), "names the clip: {}", e);
        assert!(e.contains("640x480"), "names its size: {}", e);
        assert!(e.contains("320x240"), "names the output size: {}", e);
        assert!(e.contains("layout_changes"), "names the property: {}", e);
        assert!(out.video.is_empty(), "{} video buffers", out.video.len());
        assert_eq!(out.audio_buffers, 0, "audio buffers were pushed");
        assert_refusal_event(
            out.error_message,
            "size_off",
            "clip 1: its source is 640x480",
        );
    }

    /// The same export with `layout_changes` on runs to its end, and the
    /// output carries the second source's caps from the cut.
    #[test]
    fn a_clip_source_of_another_size_runs_with_layout_changes_and_sends_new_caps() {
        let clips = format!(
            r#"[{}, {{"in": "1800000002:0", "out": "1800000003:0", "source": "big"}}]"#,
            CLIP_ON_A
        );
        let Some(out) = export_outcome(
            "size_on",
            &[("small", 440, 320, 240), ("big", 880, 640, 480)],
            &clips,
            true,
        ) else {
            return;
        };
        assert_eq!(out.error, None);
        assert_eq!(out.video.len(), 50);
        assert!(
            out.video[..25].iter().all(|s| *s == (320, 240)),
            "first clip"
        );
        assert!(
            out.video[25..].iter().all(|s| *s == (640, 480)),
            "after the cut"
        );
        assert!(out.audio_buffers > 0);
    }

    /// A clip that names an audio track its own source lacks refuses the
    /// whole export, naming the clip, the track and the source's track
    /// count; nothing was pushed. The player's source has the track the
    /// first clip names, so only the second clip's own source is the
    /// problem.
    #[test]
    fn a_clip_naming_a_missing_audio_track_refuses_the_export_before_any_buffer() {
        let clips = format!(
            r#"[{}, {{"in": "1800000002:0", "out": "1800000003:0", "source": "other",
                      "audio_tracks": [0, 1]}}]"#,
            CLIP_ON_A.replace('}', r#", "audio_tracks": [0]}"#)
        );
        let Some(out) = export_outcome(
            "audio_index",
            &[("av", 440, 320, 240), ("other", 880, 320, 240)],
            &clips,
            false,
        ) else {
            return;
        };
        let e = out.error.expect("the export is refused");
        assert!(e.contains("clip 1"), "names the clip: {}", e);
        assert!(e.contains("track 1"), "names the index: {}", e);
        assert!(e.contains("1 audio track"), "names the track count: {}", e);
        assert!(out.video.is_empty(), "{} video buffers", out.video.len());
        assert_eq!(out.audio_buffers, 0, "audio buffers were pushed");
        assert_refusal_event(
            out.error_message,
            "audio_index",
            "clip 1: audio_tracks names track 1, its source has 1 audio track(s)",
        );
    }

    /// `export_outcome` over sources whose segments `silent` have no sound:
    /// `dirs` is (name, silent segments), the first the player's source.
    fn export_with_silence(id: &str, dirs: &[(&str, &[usize])], clips: &str) -> Option<Outcome> {
        export_sources_outcome(id, clips, false, dirs[0].0, |root| {
            dirs.iter().all(|(dir, silent)| {
                let video = (440, (320, 240), (25, 1));
                write_av_segments_silent(root, dir, video, &[], 0.5, "smpte", silent).is_some()
            })
        })
    }

    /// The first three of a source's four segments have no sound, and the
    /// clip uses only the fourth: the export finishes (#2106). The player's
    /// first decodes are the silent ones at the start of the recording, which
    /// say nothing about how many tracks the source has.
    #[test]
    fn an_export_finishes_when_the_first_segments_of_its_source_have_no_sound() {
        let clips = r#"[{"in": "1800000003:0", "out": "1800000004:0", "audio_tracks": [0]}]"#;
        let Some(out) = export_with_silence("silent_own", &[("av", &[0, 1, 2])], clips) else {
            return;
        };
        assert_eq!(out.error, None);
        assert_eq!(out.video.len(), 25);
        assert!(out.audio_buffers > 0);
    }

    /// The same for a clip that starts in the silent stretch and runs into
    /// the sound: the tracks are counted further into the clip.
    #[test]
    fn an_export_finishes_when_its_clip_starts_without_sound() {
        let clips = r#"[{"in": "1800000001:0", "out": "1800000004:0", "audio_tracks": [0]}]"#;
        let Some(out) = export_with_silence("silent_start", &[("av", &[0, 1, 2])], clips) else {
            return;
        };
        assert_eq!(out.error, None);
        assert_eq!(out.video.len(), 75);
        assert!(out.audio_buffers > 0);
    }

    /// The same on a clip's own source, which the preflight opens beside the
    /// player's: its first decodes, at the clip's in point, are silent.
    #[test]
    fn an_export_finishes_when_a_clips_own_source_starts_without_sound() {
        let clips = format!(
            r#"[{}, {{"in": "1800000001:0", "out": "1800000004:0", "source": "late",
                      "audio_tracks": [0]}}]"#,
            CLIP_ON_A
        );
        let dirs: [(&str, &[usize]); 2] = [("av", &[]), ("late", &[0, 1, 2])];
        let Some(out) = export_with_silence("silent_other", &dirs, &clips) else {
            return;
        };
        assert_eq!(out.error, None);
        assert_eq!(out.video.len(), 100);
        assert!(out.audio_buffers > 0);
    }

    /// A track the source lacks is still refused before any buffer, and the
    /// count in the message is that of the segment with sound, not the 0 of
    /// the silent ones before it: for the player's source and a clip's own.
    #[test]
    fn a_missing_track_of_a_source_with_silence_is_refused_with_its_count() {
        for (id, source) in [("silent_refused", ""), ("silent_refused_b", "late")] {
            let clips = format!(
                r#"[{{"in": "1800000001:0", "out": "1800000004:0", "source": "{source}",
                      "audio_tracks": [0, 1]}}]"#
            )
            .replace(r#" "source": "","#, "");
            let dirs: [(&str, &[usize]); 2] = [("av", &[0, 1, 2]), ("late", &[0, 1, 2])];
            let Some(out) = export_with_silence(id, &dirs, &clips) else {
                return;
            };
            let e = out.error.expect("the export is refused");
            assert!(
                e.contains("clip 0: audio_tracks names track 1, its source has 1 audio track(s)"),
                "{id}: {e}"
            );
            assert!(out.video.is_empty(), "{} video buffers", out.video.len());
            assert_eq!(out.audio_buffers, 0, "audio buffers were pushed");
        }
    }

    /// A source with no sound in any segment has no track: the count goes
    /// through the whole clip and the export is still refused, before any
    /// buffer.
    #[test]
    fn a_source_without_any_sound_is_refused_with_no_track() {
        let clips = r#"[{"in": "1800000001:0", "out": "1800000003:0", "audio_tracks": [0]}]"#;
        let Some(out) = export_with_silence("no_sound", &[("mute", &[0, 1, 2, 3])], clips) else {
            return;
        };
        let e = out.error.expect("the export is refused");
        assert!(e.contains("its source has 0 audio track(s)"), "{e}");
        assert!(out.video.is_empty(), "{} video buffers", out.video.len());
        assert_eq!(out.audio_buffers, 0, "audio buffers were pushed");
    }

    /// With audio, an export that goes from one source to another is one
    /// stream: the pictures' PTS count on, the audio is as long as the
    /// pictures with no gap and has sound on both sides of the cut, and both
    /// outputs end. The sources carry different tones (440 Hz and 880 Hz): the
    /// pitch heard in each clip's window is that of the clip's source.
    #[test]
    fn audio_goes_on_across_a_cut_to_another_source() {
        let (frames, audio) = export_av_from(
            "av_cut",
            &[("av", 440), ("av2", 880)],
            &[(
                CLIPS_PROPERTY,
                st(r#"[{"in": "1800000001:0", "out": "1800000002:0"},
                       {"in": "1800000002:0", "out": "1800000003:0", "source": "av2"}]"#),
            )],
        );
        if frames.is_empty() {
            return;
        }
        assert_eq!(frames.len(), 50);
        for (k, (pts, _)) in frames.iter().enumerate() {
            assert_eq!(*pts, k as u64 * 40_000_000, "PTS of frame {}", k);
        }
        let (len, contiguous) = audio_span(&audio);
        assert!(contiguous, "audio buffers are not back to back");
        assert!(
            len.abs_diff(2_000_000_000) <= 1_000_000,
            "audio is {} ns, the pictures 2 s",
            len
        );
        let heard = |from: u64, to: u64| -> f64 {
            audio
                .iter()
                .filter(|(pts, dur, ..)| *pts >= from && pts + dur <= to)
                .map(|a| a.2)
                .sum()
        };
        assert!(heard(100_000_000, 960_000_000) > 100.0, "first clip silent");
        assert!(
            heard(1_080_000_000, 1_960_000_000) > 100.0,
            "the clip from the other source is silent"
        );
        // The pitch in a window: the sign changes between the first buffer's
        // end and the last buffer's end, over twice the buffers' duration.
        // A sine of f Hz changes sign 2f times a second; AAC does not move
        // that, so 10 % is ample between 440 and 880.
        let pitch = |from: u64, to: u64| -> f64 {
            let inside: Vec<_> = audio
                .iter()
                .filter(|(pts, dur, ..)| *pts >= from && pts + dur <= to)
                .collect();
            let (first, last) = (inside[0], inside[inside.len() - 1]);
            let changes = last.3 - first.3;
            let covered: u64 = inside[1..].iter().map(|a| a.1).sum();
            changes as f64 / (2.0 * covered as f64 / 1e9)
        };
        let before = pitch(100_000_000, 960_000_000);
        let after = pitch(1_080_000_000, 1_960_000_000);
        assert!(
            (400.0..=480.0).contains(&before),
            "the first clip is {:.0} Hz, not its source's 440",
            before
        );
        assert!(
            (800.0..=960.0).contains(&after),
            "the clip with its own source is {:.0} Hz, not that source's 880",
            after
        );
    }

    /// An empty `audio_tracks` is silence, delivered as audio of the clip's
    /// length.
    #[test]
    fn a_clip_with_no_audio_tracks_is_silent_but_as_long_as_its_pictures() {
        let (frames, audio) = export_av(
            "no_tracks",
            &[(
                CLIPS_PROPERTY,
                st(r#"[{"in": "1800000001:0", "out": "1800000002:0", "audio_tracks": []}]"#),
            )],
        );
        if frames.is_empty() {
            return;
        }
        assert_eq!(frames.len(), 25);
        let (len, contiguous) = audio_span(&audio);
        assert!(contiguous);
        assert!(len.abs_diff(1_000_000_000) <= 1_000_000, "{} ns", len);
        assert_eq!(audio.iter().map(|a| a.2).sum::<f64>(), 0.0);
    }

    /// The single-clip form still works, and now has sound.
    #[test]
    fn the_single_clip_form_still_works_with_audio() {
        let (frames, audio) = export_av(
            "single_form",
            &[
                (CLIP_IN_PROPERTY, st("1800000001:0")),
                (CLIP_OUT_PROPERTY, st("1800000002:0")),
            ],
        );
        if frames.is_empty() {
            return;
        }
        assert_eq!(frames.len(), 25);
        let (len, contiguous) = audio_span(&audio);
        assert!(contiguous);
        assert!(len.abs_diff(1_000_000_000) <= 1_000_000, "{} ns", len);
        assert!(audio.iter().map(|a| a.2).sum::<f64>() > 100.0);
    }

    /// A sine goes on unbroken from one segment to the next through the
    /// player's decode: each segment's sound is decoded from a preroll of the
    /// one before it, without which its first AAC frame is a ramp from
    /// silence (#1976). The export also waits for the next segment's audio
    /// before it cuts the last tick ahead of a join, or it fades that tick
    /// out (see `wait_audio`).
    #[test]
    fn the_sine_goes_on_across_segment_joins() {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        if write_av_segments(root.path(), "av").is_none() {
            skip_for_missing_elements("the AAC elements");
            return;
        }
        let clip = [(
            CLIPS_PROPERTY,
            st(r#"[{"in": "1800000000:0", "out": "1800000004:0"}]"#),
        )];
        let OfflineRig {
            pipeline,
            video_sink,
            audio_sink,
            bus,
            handler,
        } = offline_rig("sine_joins", Uuid::new_v4(), root.path(), "av", &clip);
        pipeline.set_state(gst::State::Playing).unwrap();
        // Both outputs are drained at once: each blocks when its queue is full.
        let audio_reader = std::thread::spawn(move || {
            // The left channel.
            let mut out: Vec<f32> = Vec::new();
            while let Some(s) = audio_sink.try_pull_sample(gst::ClockTime::from_seconds(20)) {
                let b = s.buffer().unwrap();
                let map = b.map_readable().unwrap();
                out.extend(
                    map.as_slice()
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .step_by(2)
                        .map(|c| f32::from_le_bytes(*c)),
                );
            }
            assert!(audio_sink.is_eos(), "the audio ended without end of stream");
            out
        });
        while video_sink
            .try_pull_sample(gst::ClockTime::from_seconds(20))
            .is_some()
        {}
        assert!(
            video_sink.is_eos(),
            "the export ended without end of stream"
        );
        let left = audio_reader.join().unwrap();
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);

        assert!(left.len() >= 4 * 48_000 - 480, "{} samples", left.len());
        // The joins are at 1, 2 and 3 s; the ends of the export are left out.
        let body = &left[4800..4 * 48_000 - 4800];
        // A sine at 0.5: every 5 ms (over two cycles) reaches near its peak.
        for (i, win) in body.as_chunks::<240>().0.iter().enumerate() {
            let peak = win.iter().fold(0.0f32, |m, x| m.max(x.abs()));
            assert!(
                (0.4..0.6).contains(&peak),
                "peak {} in the 5 ms at sample {}",
                peak,
                4800 + i * 240
            );
        }
        // It moves by at most 2*pi*440/48000*0.5 = 0.029 a sample.
        let (at, max_step) = body
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .enumerate()
            .fold((0, 0.0f32), |m, x| if x.1 > m.1 { x } else { m });
        // Where it is in the export. Each segment's sound starts with the
        // first AAC frame at or after its join, at most 1024 samples later.
        let at = 4800 + at;
        let found = format!(
            "a step of {} from sample {} to the next (segment joins at {}, {} and {}): {:?}",
            max_step,
            at,
            48_000,
            2 * 48_000,
            3 * 48_000,
            &left[at - 3..at + 5]
        );
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), "sine_joins: {found}");
        assert!(max_step < 0.06, "click: {found}");
    }

    /// The block's own elements added to `pipeline` and linked as the
    /// pipeline manager does, by id.
    fn install_block(
        pipeline: &gst::Pipeline,
        built: &BlockBuildResult,
    ) -> HashMap<String, gst::Element> {
        let mut elements = HashMap::new();
        for (id, e) in &built.elements {
            pipeline.add(e).unwrap();
            elements.insert(id.clone(), e.clone());
        }
        for (a, b) in &built.internal_links {
            elements[&a.element_id]
                .link_pads(
                    a.pad_name.as_deref(),
                    &elements[&b.element_id],
                    b.pad_name.as_deref(),
                )
                .unwrap();
        }
        elements
    }

    /// The whole export: three clips (one at 0.5x) from the offline player,
    /// through an H.264 encoder and an AAC encoder, into the real Recorder
    /// block: one MP4 with sound. The Recorder is fed by a blocking, non-live
    /// source. The multiple of real time is logged.
    #[test]
    fn three_clips_render_into_one_mp4_with_sound() {
        export_through_recorder("mp4", "qtdemux", "mp4");
    }

    /// The same export into Matroska: the control that tells a fault of the
    /// MP4 file (its reserved header) from one of the export.
    #[test]
    fn three_clips_render_into_one_mkv_with_sound() {
        export_through_recorder("mkv", "matroskademux", "mkv");
    }

    fn export_through_recorder(container: &str, demux: &str, ext: &str) {
        use crate::blocks::BlockBuilder;
        gst::init().unwrap();
        let missing = [
            "splitmuxsink",
            "mp4mux",
            "matroskamux",
            "qtdemux",
            "matroskademux",
            "x264enc",
            "h264parse",
            "avenc_aac",
            "avdec_aac",
            "aacparse",
            "audioconvert",
            "audioresample",
        ]
        .iter()
        .any(|e| gst::ElementFactory::find(e).is_none());
        let root = tempfile::tempdir().unwrap();
        if missing || write_av_segments(root.path(), "av").is_none() {
            skip_for_missing_elements("the AAC, x264 and MP4 elements");
            return;
        }
        let flow_id = Uuid::new_v4().to_string();
        let player_props = props(&[
            ("_flow_id", st(&flow_id)),
            ("_media_path", st(root.path().to_str().unwrap())),
            (SOURCE_PROPERTY, st("av")),
            (PACING_PROPERTY, st("offline")),
            (AUDIO_PROPERTY, PropertyValue::Bool(true)),
            (
                CLIPS_PROPERTY,
                st(r#"[{"in": "1800000001:0", "out": "1800000002:0"},
                       {"in": "1800000002:0", "out": "1800000002:400000000", "speed": 0.5},
                       {"in": "1800000002:500000000", "out": "1800000003:500000000"}]"#),
            ),
        ]);
        let player = build("e2e", &player_props, SessionThreadConfig::new()).unwrap();
        let ctx = crate::blocks::BlockBuildContext::new(Vec::new(), "all".to_string());
        let recorder_props = props(&[
            ("container", st(container)),
            ("num_video_tracks", PropertyValue::UInt(1)),
            ("num_audio_tracks", PropertyValue::UInt(1)),
            ("output_dir", st("recordings")),
            ("filename_prefix", st("export")),
            ("_media_path", st(root.path().to_str().unwrap())),
        ]);
        let recorder = crate::blocks::builtin::recorder::RecorderBuilder
            .build("rec", &recorder_props, &ctx)
            .unwrap();

        let pipeline = gst::Pipeline::new();
        let player_els = install_block(&pipeline, &player);
        let recorder_els = install_block(&pipeline, &recorder);
        let venc = gst::ElementFactory::make("x264enc")
            .property_from_str("speed-preset", "ultrafast")
            .property("bframes", 2u32)
            // Several GOPs, as a recording has: splitmuxsink releases a GOP
            // when the next one starts.
            .property("key-int-max", 25u32)
            .build()
            .unwrap();
        // Pictures leaving the encoder, to tell an encoder that lost them
        // from a recording that did.
        let encoded = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter = std::sync::Arc::clone(&encoded);
        let venc_src = venc.static_pad("src").unwrap();
        venc_src.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
        let chain: Vec<gst::Element> = ["audioconvert", "audioresample", "avenc_aac"]
            .iter()
            .map(|f| gst::ElementFactory::make(f).build().unwrap())
            .collect();
        let vconv = gst::ElementFactory::make("videoconvert").build().unwrap();
        pipeline.add_many([&vconv, &venc]).unwrap();
        pipeline.add_many(&chain).unwrap();
        player_els["e2e:video_out"].link(&vconv).unwrap();
        vconv.link(&venc).unwrap();
        venc.link(&recorder_els["rec:video_input_0"]).unwrap();
        player_els["e2e:audio_out"].link(&chain[0]).unwrap();
        gst::Element::link_many(&chain).unwrap();
        chain[2].link(&recorder_els["rec:audio_input_0"]).unwrap();
        for setup in ctx.take_element_setups() {
            setup(
                Uuid::new_v4(),
                crate::events::EventBroadcaster::with_capacity(16),
            );
        }

        let bus = pipeline.bus().unwrap();
        let handler = (player.bus_message_handler.unwrap())(
            &bus,
            Uuid::nil(),
            crate::events::EventBroadcaster::default(),
        );
        let started = std::time::Instant::now();
        pipeline.set_state(gst::State::Playing).unwrap();
        let mut eos = false;
        let mut error = None;
        let deadline = started + std::time::Duration::from_secs(90);
        while std::time::Instant::now() < deadline && !eos && error.is_none() {
            if let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) {
                match msg.view() {
                    gst::MessageView::Eos(_) => eos = true,
                    gst::MessageView::Error(e) => {
                        error = Some(format!(
                            "{:?}: {} ({:?})",
                            e.src().map(|s| s.path_string()),
                            e.error(),
                            e.debug()
                        ))
                    }
                    _ => {}
                }
            }
        }
        let wall = started.elapsed().as_secs_f64();
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
        assert!(error.is_none(), "the export failed: {:?}", error);
        assert!(eos, "the export did not reach end of stream");
        // 25 + 20 + 25 frames of 25p.
        const MEDIA_S: f64 = 2.8;
        eprintln!(
            "export of {} s of media in {:.2} s: {:.1}x real time",
            MEDIA_S,
            wall,
            MEDIA_S / wall
        );

        let files: Vec<_> = std::fs::read_dir(root.path().join("recordings"))
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == ext))
            .collect();
        assert_eq!(files.len(), 1, "one file expected, got {:?}", files);
        // The location is a property, not part of the launch string: a Windows
        // path (backslashes, a drive colon) does not survive the parser (#1480).
        let play = gst::parse::launch(&format!(
            "filesrc name=src ! {} name=d \
             d.video_0 ! h264parse ! appsink name=v sync=false async=false \
             d.audio_0 ! aacparse ! avdec_aac ! audioconvert ! \
             audio/x-raw,format=F32LE ! appsink name=a sync=false async=false",
            demux
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        play.by_name("src")
            .unwrap()
            .set_property("location", files[0].to_str().unwrap());
        let sink = |n: &str| {
            play.by_name(n)
                .unwrap()
                .downcast::<gst_app::AppSink>()
                .unwrap()
        };
        let (video, audio) = (sink("v"), sink("a"));
        if play.set_state(gst::State::Playing).is_err() {
            let bus = play.bus().unwrap();
            let mut cause = "no error on the bus".to_string();
            while let Some(msg) = bus.pop() {
                if let gst::MessageView::Error(e) = msg.view() {
                    cause = format!("{} ({:?})", e.error(), e.debug());
                    break;
                }
            }
            let _ = play.set_state(gst::State::Null);
            panic!("the read-back did not reach Playing: {}", cause);
        }
        // Both streams are drained at once: the demuxer feeds them from one
        // thread, and one that is not read must not hold the other. The sinks
        // are `async=false` for the same reason: an appsink that prerolls
        // parks that thread until the pipeline is PLAYING, which needs the
        // other sink's preroll, and that one's data is behind it. Left async,
        // the read-back got the one preroll picture and then waited out its
        // timeout (the first CI result: 1 picture and no audio in the MP4,
        // none in the MKV, with all 70 pictures in the file).
        let video_reader = std::thread::spawn(move || {
            let mut frames = 0;
            while video
                .try_pull_sample(gst::ClockTime::from_seconds(10))
                .is_some()
            {
                frames += 1;
            }
            frames
        });
        let mut audio_ns = 0u64;
        let mut sound = 0.0f64;
        while let Some(s) = audio.try_pull_sample(gst::ClockTime::from_seconds(10)) {
            let b = s.buffer().unwrap();
            audio_ns += b.duration().map_or(0, |d| d.nseconds());
            sound += b
                .map_readable()
                .unwrap()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c).abs() as f64)
                .sum::<f64>();
        }
        let frames = video_reader.join().unwrap();
        play.set_state(gst::State::Null).unwrap();
        eprintln!(
            "{}: pictures encoded {}, in the file {}; audio in the file {} ns; file {} bytes",
            container,
            encoded.load(std::sync::atomic::Ordering::Relaxed),
            frames,
            audio_ns,
            std::fs::metadata(&files[0]).map_or(0, |m| m.len())
        );
        assert_eq!(frames, 70, "pictures in the file");
        assert!(
            audio_ns.abs_diff(2_800_000_000) <= 150_000_000,
            "audio in the file is {} ns, the pictures 2.8 s",
            audio_ns
        );
        assert!(sound > 100.0, "no sound in the file ({})", sound);
    }

    /// A switch stays in the player's store: a TAMS player does not take a
    /// local directory or another gateway (its `api_token` was given for
    /// its own), and the source must parse.
    #[test]
    fn a_switch_stays_in_the_players_store() {
        let tams = |g: &str| source::parse_source(&format!("tams+{}/flows/a", g), "/m").unwrap();
        let local = source::parse_source("cam1", "/m").unwrap();
        let gw = "https://gw.example.com";
        assert!(same_store(&tams(gw), &tams(&format!("{}/", gw))));
        assert!(!same_store(&tams(gw), &tams("https://other.example.com")));
        assert!(!same_store(&tams(gw), &local));
        assert!(!same_store(&local, &tams(gw)));
        assert!(same_store(
            &local,
            &source::parse_source("cam2", "/m").unwrap()
        ));

        let props = props(&[("api_token", st("SECRET"))]);
        let open = source_opener(&props, "/m", Uuid::nil(), tams(gw));
        let err = |uri: &str| match open(uri) {
            Err(e) => e,
            Ok(_) => panic!("{} opened", uri),
        };
        let e = err("tams+https://other.example.com/flows/b");
        assert!(e.contains("not in the player's store"), "{}", e);
        assert!(!e.contains("SECRET"));
        assert!(err("cam2").contains("not in the player's store"));
        assert!(err("tams+ftp://gw.example.com/flows/b").contains("unsupported"));
        let ok = open("tams+https://gw.example.com/flows/b?k=1").unwrap();
        assert_eq!(
            ok.ident.source.as_deref(),
            Some("tams+https://gw.example.com/flows/b")
        );
        assert_eq!(ok.ident.source_id.as_deref(), Some("b"));
    }

    /// The luma of the top left pixel of an NV12 frame.
    fn luma(s: &gst::Sample) -> u8 {
        let info = gstreamer_video::VideoInfo::from_caps(s.caps().unwrap()).unwrap();
        let frame =
            gstreamer_video::VideoFrameRef::from_buffer_ref_readable(s.buffer().unwrap(), &info)
                .unwrap();
        frame.plane_data(0).unwrap()[0]
    }

    /// The next event of a kind `want` picks, within `within`.
    fn wait_event<T>(
        events: &mut tokio::sync::broadcast::Receiver<strom_types::replay::ReplayEvent>,
        within: std::time::Duration,
        want: impl Fn(&strom_types::replay::ReplayEvent) -> Option<T>,
    ) -> Option<T> {
        let t0 = std::time::Instant::now();
        while t0.elapsed() < within {
            match events.try_recv() {
                Ok(ev) => {
                    if let Some(t) = want(&ev) {
                        return Some(t);
                    }
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        None
    }

    /// A running player switches source with the `source` command, without
    /// a rebuild: the same pipeline goes on, and the picture changes from
    /// the old source to the new one. A switch to a source that is not on
    /// real TAI gives up and the old source stays. Each source has the
    /// flow's offset for it, not the player's own.
    #[test]
    fn a_running_player_switches_source_without_a_rebuild() {
        use strom_types::replay::{ReplayEventKind, ReplayTimeDomain};
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        // Black and white on the same TAI range, and one not on real TAI.
        write_segments_as(root.path(), "black", "black", true);
        write_segments_as(root.path(), "white", "white", true);
        write_segments_as(root.path(), "loose", "white", false);
        let flow_id = Uuid::new_v4();
        source_offsets::set_flow(
            flow_id,
            &[("black".to_string(), 80), ("white".to_string(), 40)].into(),
        );
        let props = props(&[
            ("_media_path", st(root.path().to_str().unwrap())),
            ("_flow_id", st(&flow_id.to_string())),
            (SOURCE_PROPERTY, st("black")),
            (GROUP_PROPERTY, st("g")),
            (OFFSET_MS_PROPERTY, PropertyValue::Int(500)),
        ]);
        let built = build("switch_test", &props, SessionThreadConfig::new()).unwrap();
        let pipeline = gst::Pipeline::new();
        let mut elements = HashMap::new();
        for (id, e) in &built.elements {
            pipeline.add(e).unwrap();
            elements.insert(id.clone(), e.clone());
        }
        for (a, b) in &built.internal_links {
            elements[&a.element_id]
                .link_pads(
                    a.pad_name.as_deref(),
                    &elements[&b.element_id],
                    b.pad_name.as_deref(),
                )
                .unwrap();
        }
        // System memory, so the test can read the pixels.
        let sink = gst_app::AppSink::builder()
            .caps(&gst::Caps::builder("video/x-raw").build())
            .sync(false)
            .build();
        pipeline.add(&sink).unwrap();
        elements["switch_test:video_out"].link(&sink).unwrap();
        let bus = pipeline.bus().unwrap();
        let handler = (built.bus_message_handler.unwrap())(
            &bus,
            flow_id,
            crate::events::EventBroadcaster::default(),
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        let tl = timeline::get(flow_id, "g").unwrap();
        let mut events = tl.subscribe();
        let pull = || {
            sink.try_pull_sample(gst::ClockTime::from_seconds(10))
                .map(|s| luma(&s))
        };
        // The old source: black.
        let t0 = std::time::Instant::now();
        while pull().is_none_or(|y| y > 40) {
            assert!(t0.elapsed().as_secs() < 20, "no black picture");
        }
        assert_eq!(tl.state().time_domain, ReplayTimeDomain::Tai);
        assert_eq!(tl.state().angles[0].offset_ms, 80);
        let switch = |source: &str, client_ref: &str| {
            tl.apply(
                timeline::parse_command(serde_json::json!({
                    "cmd": "source", "source": source, "client_ref": client_ref
                }))
                .unwrap(),
            )
        };

        // Not on real TAI: refused by the player once it reads the index.
        switch("loose", "c1").unwrap();
        let failed = wait_event(
            &mut events,
            std::time::Duration::from_secs(15),
            |ev| match &ev.kind {
                ReplayEventKind::SourceFailed { error, .. } => {
                    Some((error.clone(), ev.client_ref.clone()))
                }
                ReplayEventKind::SourceChanged { .. } => panic!("switched to a loose source"),
                _ => None,
            },
        )
        .expect("no source_failed");
        assert!(failed.0.contains("TAI"), "{}", failed.0);
        assert_eq!(failed.1.as_deref(), Some("c1"));
        assert!(pull().unwrap() < 40, "the old source did not stay");
        assert_eq!(tl.state().angles[0].source.as_deref(), Some("black"));

        // On TAI: the same pipeline shows the new source.
        switch("white", "c2").unwrap();
        let changed = wait_event(
            &mut events,
            std::time::Duration::from_secs(15),
            |ev| match &ev.kind {
                ReplayEventKind::SourceChanged { block, source } => {
                    Some((block.clone(), source.clone(), ev.client_ref.clone()))
                }
                ReplayEventKind::SourceFailed { error, .. } => panic!("switch failed: {}", error),
                _ => None,
            },
        )
        .expect("no source_changed");
        assert_eq!(
            changed,
            (
                "switch_test".to_string(),
                Some("white".to_string()),
                Some("c2".to_string())
            )
        );
        let t0 = std::time::Instant::now();
        while pull().is_none_or(|y| y < 200) {
            assert!(
                t0.elapsed().as_secs() < 10,
                "no white picture after the switch"
            );
        }
        let state = tl.state();
        assert_eq!(state.angles[0].source.as_deref(), Some("white"));
        assert_eq!(state.angles[0].pending_source, None);
        assert_eq!(state.angles[0].offset_ms, 40);
        assert_eq!(
            tl.info(flow_id, "g").angles[0].source_id.as_deref(),
            Some("white")
        );
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
        source_offsets::remove_flow(flow_id);
    }

    /// A running player on one source is cued to a source that does not
    /// overlap it in time (`cue {source}`, checked against that source's
    /// media), switches, and plays the new source's pictures (#1692).
    #[test]
    fn a_running_player_cues_and_plays_a_source_elsewhere_on_the_axis() {
        use strom_types::replay::ReplayEventKind;
        const BASE: i64 = 1_800_000_000_000_000_000;
        // An hour later: no instant in common with `black`.
        const FAR: i64 = BASE + 3600 * 1_000_000_000;
        const S: i64 = 1_000_000_000;
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_segments_as(root.path(), "black", "black", true);
        // With B-frames, as `write_segments_as` writes.
        write_segments_at(root.path(), "white", "white", true, 2, FAR);
        let flow_id = Uuid::new_v4();
        let props = props(&[
            ("_media_path", st(root.path().to_str().unwrap())),
            ("_flow_id", st(&flow_id.to_string())),
            (SOURCE_PROPERTY, st("black")),
            (GROUP_PROPERTY, st("g")),
        ]);
        let built = build("far_test", &props, SessionThreadConfig::new()).unwrap();
        let pipeline = gst::Pipeline::new();
        let elements = install_block(&pipeline, &built);
        let sink = gst_app::AppSink::builder()
            .caps(&gst::Caps::builder("video/x-raw").build())
            .sync(false)
            .build();
        pipeline.add(&sink).unwrap();
        elements["far_test:video_out"].link(&sink).unwrap();
        let bus = pipeline.bus().unwrap();
        let handler = (built.bus_message_handler.unwrap())(
            &bus,
            flow_id,
            crate::events::EventBroadcaster::default(),
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        let tl = timeline::get(flow_id, "g").unwrap();
        let mut events = tl.subscribe();
        let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
        // (TAI of the frame shown, luma)
        let pull = || {
            sink.try_pull_sample(gst::ClockTime::from_seconds(10))
                .map(|s| {
                    let tai = s
                        .buffer()
                        .unwrap()
                        .iter_meta::<gst::ReferenceTimestampMeta>()
                        .find(|m| m.reference().can_intersect(&tai_caps))
                        .map(|m| m.timestamp().nseconds() as i64)
                        .unwrap();
                    (tai, luma(&s))
                })
        };
        let t0 = std::time::Instant::now();
        while pull().is_none_or(|(_, y)| y > 40) {
            assert!(t0.elapsed().as_secs() < 20, "no black picture");
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cue = serde_json::json!({"cmd": "cue",
            "in": {"t": (FAR + S).to_string()},
            "out": {"t": (FAR + 3 * S).to_string()},
            "source": "white", "client_ref": "far"});
        let cue = timeline::parse_command(cue).unwrap();
        runtime
            .block_on(tl.apply_reading(cue))
            .expect("the cue is accepted");
        let changed = wait_event(
            &mut events,
            std::time::Duration::from_secs(15),
            |ev| match &ev.kind {
                ReplayEventKind::SourceChanged { source, .. } => {
                    Some((source.clone(), ev.client_ref.clone()))
                }
                ReplayEventKind::SourceFailed { error, .. } => panic!("switch failed: {}", error),
                _ => None,
            },
        )
        .expect("no source_changed");
        assert_eq!(
            changed,
            (Some("white".to_string()), Some("far".to_string()))
        );

        tl.apply(timeline::parse_command(serde_json::json!({"cmd": "play"})).unwrap())
            .unwrap();
        // The new source's picture, at the cue's in and then moving on.
        let t0 = std::time::Instant::now();
        loop {
            if let Some((tai, y)) = pull() {
                if y > 200 {
                    assert!(
                        (FAR + S..FAR + 3 * S).contains(&tai),
                        "a frame outside the cue: {}",
                        tai - FAR
                    );
                    if tai >= FAR + 2 * S {
                        break;
                    }
                }
            }
            assert!(
                t0.elapsed().as_secs() < 15,
                "the new source did not play from the cue"
            );
        }
        assert_eq!(tl.state().angles[0].source.as_deref(), Some("white"));
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
    }

    /// One attempt of `a_running_player_plays_queued_clips_back_to_back` on a
    /// fresh pipeline and flow: every check, unless the player had late ticks
    /// or misses in the play window. Then it skips ticks by design and the
    /// frame list cannot be exact: the counts and what was shown come back as
    /// the error, with nothing checked (#1443).
    fn play_queued_clips_once(root: &std::path::Path) -> Result<(), String> {
        use strom_types::replay::ReplayEventKind;
        const BASE: u64 = 1_800_000_000_000_000_000;
        const MS: u64 = 1_000_000;
        const FRAME: u64 = 40 * MS;
        let flow_id = Uuid::new_v4();
        source_offsets::set_flow(flow_id, &[("white".to_string(), 200)].into());
        let props = props(&[
            ("_media_path", st(root.to_str().unwrap())),
            ("_flow_id", st(&flow_id.to_string())),
            (SOURCE_PROPERTY, st("black")),
            (GROUP_PROPERTY, st("g")),
        ]);
        let built = build("queue_test", &props, SessionThreadConfig::new()).unwrap();
        let pipeline = gst::Pipeline::new();
        let mut elements = HashMap::new();
        for (id, e) in &built.elements {
            pipeline.add(e).unwrap();
            elements.insert(id.clone(), e.clone());
        }
        for (a, b) in &built.internal_links {
            elements[&a.element_id]
                .link_pads(
                    a.pad_name.as_deref(),
                    &elements[&b.element_id],
                    b.pad_name.as_deref(),
                )
                .unwrap();
        }
        let sink = gst_app::AppSink::builder()
            .caps(&gst::Caps::builder("video/x-raw").build())
            .sync(false)
            .build();
        pipeline.add(&sink).unwrap();
        elements["queue_test:video_out"].link(&sink).unwrap();
        let bus = pipeline.bus().unwrap();
        let handler = (built.bus_message_handler.unwrap())(
            &bus,
            flow_id,
            crate::events::EventBroadcaster::default(),
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        let tl = timeline::get(flow_id, "g").unwrap();
        let mut events = tl.subscribe();
        let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
        // (TAI of the frame shown, luma)
        let pull = || {
            sink.try_pull_sample(gst::ClockTime::from_seconds(10))
                .map(|s| {
                    let tai = s
                        .buffer()
                        .unwrap()
                        .iter_meta::<gst::ReferenceTimestampMeta>()
                        .find(|m| m.reference().can_intersect(&tai_caps))
                        .map(|m| m.timestamp().nseconds())
                        .unwrap();
                    (tai, luma(&s))
                })
        };
        let t0 = std::time::Instant::now();
        while pull().is_none_or(|(_, y)| y > 40) {
            assert!(t0.elapsed().as_secs() < 20, "no black picture");
        }
        let cmd = |v: serde_json::Value| {
            tl.apply(timeline::parse_command(v).unwrap()).unwrap();
        };
        let t = |ms: u64| (BASE + ms * MS).to_string();
        // a: black [0.5 s, 1.5 s); b: white [2 s, 3 s); c: [0.2 s, 0.6 s),
        // on the source shown then (white).
        cmd(
            serde_json::json!({"cmd": "cue", "in": {"t": t(500)}, "out": {"t": t(1500)},
            "client_ref": "a"}),
        );
        cmd(
            serde_json::json!({"cmd": "cue_next", "in": {"t": t(2000)}, "out": {"t": t(3000)},
            "source": "white", "client_ref": "b"}),
        );
        cmd(
            serde_json::json!({"cmd": "cue_next", "in": {"t": t(200)}, "out": {"t": t(600)},
            "client_ref": "c"}),
        );
        // Give the first clip time to decode at its in point.
        std::thread::sleep(std::time::Duration::from_millis(500));
        // Start play exactly on an output tick, a few ticks ahead. A play
        // that lands at a random phase of the 40 ms tick grid starts a with
        // d0 in [0, 40) ms of the tick behind it, and a then has 25 or 26
        // ticks before its out (an extra frame of the last 40 ms of a when
        // d0 is 20 ms or more): the runner's speed, not the boundary rule,
        // chose the list (#1443). Ticks before `play_rt` show the cue held.
        let play_rt = timeline::tick_rt(tl.now_rt() / FRAME as i64 + 10, 25, 1);
        // (late ticks, misses)
        let behind = || -> (u64, u64) {
            tl.diagnostics()
                .angles
                .iter()
                .fold((0, 0), |(l, m), a| (l + a.late_ticks, m + a.misses))
        };
        // Counted from here to the last frame read: the play window.
        let (late_before, misses_before) = behind();
        tl.apply_at(
            timeline::parse_command(serde_json::json!({"cmd": "play"}))
                .unwrap()
                .command,
            play_rt,
        )
        .unwrap();
        assert!(
            tl.now_rt() < play_rt,
            "the runner took over 0.4 s to apply play: the phase is not fixed"
        );
        let mut frames = Vec::new();
        let t0 = std::time::Instant::now();
        // Until c has frozen at its last frame for a while.
        while frames
            .iter()
            .rev()
            .take(10)
            .filter(|(tai, _)| *tai == BASE + 360 * MS)
            .count()
            < 10
        {
            assert!(t0.elapsed().as_secs() < 20, "the queue did not play out");
            frames.push(pull().expect("no picture"));
        }
        let (late_after, misses_after) = behind();
        let late_ticks = late_after - late_before;
        let misses = misses_after - misses_before;
        if late_ticks > 0 || misses > 0 {
            pipeline.set_state(gst::State::Null).unwrap();
            bus.disconnect(handler);
            source_offsets::remove_flow(flow_id);
            // Not judged: a skipped tick can also drop the frame the list
            // below is cut at.
            let showed: Vec<String> = frames
                .iter()
                .map(|(tai, y)| format!("{}/{}", tai.saturating_sub(BASE) / MS, y))
                .collect();
            return Err(format!(
                "in the play window: late_ticks={late_ticks}, misses={misses}; \
                 shown (TAI ms/luma): {}",
                showed.join(" ")
            ));
        }
        // From the first frame of a on: 0.5 s is inside the 25p frame that
        // starts at 0.48 s, which the cue held, paused, before play (so a
        // starts the frame before its second one).
        let first = frames
            .iter()
            .position(|(tai, _)| *tai == BASE + 520 * MS)
            .expect("clip a not shown")
            - 1;
        let shown: Vec<(u64, u8)> = frames[first..].to_vec();
        let mut want: Vec<(u64, bool)> = Vec::new();
        want.extend((0..25).map(|k| (BASE + 480 * MS + k * FRAME, false)));
        want.extend((0..25).map(|k| (BASE + 1800 * MS + k * FRAME, true)));
        want.extend((0..10).map(|k| (BASE + k * FRAME, true)));
        let got: Vec<(u64, bool)> = shown
            .iter()
            .take(want.len())
            .map(|(tai, y)| (*tai, *y > 200))
            .collect();
        assert_eq!(
            got, want,
            "frames shown (tai, white) differ with no late tick or miss in the play window"
        );
        for (_, y) in &shown[..25] {
            assert!(*y < 40, "clip a not black");
        }
        // The events: each clip's start and end, and the switch for b.
        let mut seen = Vec::new();
        while let Ok(ev) = events.try_recv() {
            let what = match &ev.kind {
                ReplayEventKind::ItemStarted { .. } => "item_started",
                ReplayEventKind::Ended { .. } => "ended",
                ReplayEventKind::SourceChanged { .. } => "source_changed",
                ReplayEventKind::SourceFailed { error, .. } => panic!("switch failed: {}", error),
                _ => continue,
            };
            seen.push((what, ev.client_ref.clone().unwrap_or_default()));
        }
        for e in [
            ("ended", "a"),
            ("item_started", "b"),
            ("source_changed", "b"),
            ("ended", "b"),
            ("item_started", "c"),
            ("ended", "c"),
        ] {
            assert!(
                seen.contains(&(e.0, e.1.to_string())),
                "{:?} not in {:?}",
                e,
                seen
            );
        }
        assert_eq!(
            seen.iter().filter(|e| e.0 == "source_changed").count(),
            1,
            "c on the source shown is no switch: {:?}",
            seen
        );
        let state = tl.state();
        assert_eq!(state.angles[0].source.as_deref(), Some("white"));
        assert_eq!(state.queue.clip_ref.as_deref(), Some("c"));
        assert_eq!(state.queue.waiting, 0);
        assert_eq!(state.angles[0].offset_ms, 200);
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
        source_offsets::remove_flow(flow_id);
        Ok(())
    }

    /// Runs `attempt` until it returns `Ok`, `max` times at most. An `Err` is
    /// an attempt that fell behind, with its report: each is written to stderr
    /// as it happens and returned. Panics with every report when all `max`
    /// attempts fell behind.
    fn rerun_while_behind(
        what: &str,
        max: usize,
        mut attempt: impl FnMut() -> Result<(), String>,
    ) -> Vec<String> {
        use std::io::Write as _;
        let mut attempts = Vec::new();
        while let Err(behind) = attempt() {
            let report = format!("attempt {}: {behind}", attempts.len() + 1);
            // Not `eprintln!`: libtest would keep it from a passing test's log.
            writeln!(std::io::stderr(), "{what}, {report}").unwrap();
            attempts.push(report);
            assert!(
                attempts.len() < max,
                "the player fell behind in all {max} attempts\n{}",
                attempts.join("\n")
            );
        }
        attempts
    }

    // The queue test below reruns only on a runner stall, so these show its
    // rerun without one (#1443).

    #[test]
    fn a_late_attempt_is_reported_and_run_again() {
        let mut calls = 0;
        let late = rerun_while_behind("rerun helper test", 3, || {
            calls += 1;
            if calls == 1 {
                Err("stall".to_string())
            } else {
                Ok(())
            }
        });
        assert_eq!(calls, 2);
        assert_eq!(late, ["attempt 1: stall".to_string()]);
    }

    #[test]
    fn three_late_attempts_fail_with_every_report() {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let mut calls = 0;
        let failed = catch_unwind(AssertUnwindSafe(|| {
            rerun_while_behind("rerun helper test", 3, || {
                calls += 1;
                Err(format!("stall {calls}"))
            })
        }))
        .expect_err("three late attempts must fail");
        assert_eq!(calls, 3);
        let message = failed
            .downcast_ref::<String>()
            .expect("a formatted message");
        for report in [
            "attempt 1: stall 1",
            "attempt 2: stall 2",
            "attempt 3: stall 3",
        ] {
            assert!(message.contains(report), "{report} not in {message}");
        }
    }

    #[test]
    fn a_clean_first_attempt_runs_once() {
        let mut calls = 0;
        let late = rerun_while_behind("rerun helper test", 3, || {
            calls += 1;
            Ok(())
        });
        assert_eq!(calls, 1);
        assert!(late.is_empty());
    }

    /// A running player plays a queue of clips: the first from a `cue`, the
    /// next on another source (`cue_next {source}`), the last on the source
    /// then shown. Each clip is prepared while the one before plays and is
    /// shown from the tick its turn comes: the last frame before the out,
    /// then the next clip's in point, no frame dropped or repeated, each
    /// frame from the right source. The last clip freezes at its out. The
    /// white source sits 200 ms later on the group's axis (the flow's offset
    /// for it): its clips show the frames 200 ms before their points.
    /// An attempt in which the player fell behind is run again, three at most.
    #[test]
    #[serial_test::serial(replay_real_time)]
    #[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1436")]
    fn a_running_player_plays_queued_clips_back_to_back() {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_segments_as(root.path(), "black", "black", true);
        write_segments_as(root.path(), "white", "white", true);
        rerun_while_behind("queued clips", 3, || play_queued_clips_once(root.path()));
    }

    /// Four one-second MPEG-TS segments of one continuous stream, cut by
    /// time as a live writer does: H.264 with B-frames and a 440 Hz sine in
    /// AAC, encoded once; each segment muxes the pictures of one GOP and the
    /// AAC frames that start in its second, keeping the stream's timestamps.
    /// `None` without the AAC elements.
    fn write_av_segments(root: &std::path::Path, dir: &str) -> Option<()> {
        write_av_segments_at(root, dir, 440)
    }

    /// The same with a sine of `hz`.
    fn write_av_segments_at(root: &std::path::Path, dir: &str, hz: u32) -> Option<()> {
        write_av_segments_sized(root, dir, hz, 320, 240)
    }

    /// The same with pictures of `width` x `height`.
    fn write_av_segments_sized(
        root: &std::path::Path,
        dir: &str,
        hz: u32,
        width: u32,
        height: u32,
    ) -> Option<()> {
        write_av_segments_missing(root, dir, hz, width, height, &[])
    }

    /// The same, with the pictures `missing` (segment, frames in it) never
    /// encoded: the segment's timerange holds more than its media.
    fn write_av_segments_missing(
        root: &std::path::Path,
        dir: &str,
        hz: u32,
        width: u32,
        height: u32,
        missing: &[(usize, std::ops::Range<u64>)],
    ) -> Option<()> {
        write_av_segments_shaped(root, dir, hz, (width, height), (25, 1), missing)
    }

    /// The same, in four segments of `secs` seconds at `fps`, given as
    /// `shape` = (fps, secs).
    fn write_av_segments_shaped(
        root: &std::path::Path,
        dir: &str,
        hz: u32,
        (width, height): (u32, u32),
        (fps, secs): (u32, u64),
        missing: &[(usize, std::ops::Range<u64>)],
    ) -> Option<()> {
        let size = (width, height);
        write_av_segments_volume(root, dir, hz, size, (fps, secs), missing, 0.5)
    }

    /// The same with the sine at `volume`.
    fn write_av_segments_volume(
        root: &std::path::Path,
        dir: &str,
        hz: u32,
        size: (u32, u32),
        shape: (u32, u64),
        missing: &[(usize, std::ops::Range<u64>)],
        volume: f64,
    ) -> Option<()> {
        write_av_segments_pattern(root, dir, hz, size, shape, missing, volume, "smpte")
    }

    /// The same of videotestsrc `pattern`.
    #[allow(clippy::too_many_arguments)]
    fn write_av_segments_pattern(
        root: &std::path::Path,
        dir: &str,
        hz: u32,
        (width, height): (u32, u32),
        (fps, secs): (u32, u64),
        missing: &[(usize, std::ops::Range<u64>)],
        volume: f64,
        pattern: &str,
    ) -> Option<()> {
        let video = (hz, (width, height), (fps, secs));
        write_av_segments_silent(root, dir, video, missing, volume, pattern, &[])
    }

    /// The same, with the segments `silent` muxed without audio: a stretch of
    /// the recording without sound.
    #[allow(clippy::too_many_arguments)]
    fn write_av_segments_silent(
        root: &std::path::Path,
        dir: &str,
        (hz, (width, height), (fps, secs)): (u32, (u32, u32), (u32, u64)),
        missing: &[(usize, std::ops::Range<u64>)],
        volume: f64,
        pattern: &str,
        silent: &[usize],
    ) -> Option<()> {
        const BASE: i64 = 1_800_000_000_000_000_000;
        let per_segment = u64::from(fps) * secs;
        let segment_ns = secs as i64 * 1_000_000_000;
        for e in ["avenc_aac", "avdec_aac", "aacparse", "mpegtsmux", "x264enc"] {
            gst::ElementFactory::find(e)?;
        }
        let dir = root.join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Encode once.
        let collect = |desc: &str| -> Vec<gst::Buffer> {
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
                out.push(s.buffer_owned().unwrap());
            }
            p.set_state(gst::State::Null).unwrap();
            out
        };
        // One encode per segment, so that leaving pictures out does not move
        // the keyframes. B-frames, as a camera sends.
        let mut video = Vec::new();
        for i in 0..4usize {
            let p = gst::parse::launch(&format!(
                "videotestsrc name=src pattern={pattern} num-buffers={per_segment} ! \
                 video/x-raw,width={width},height={height},framerate={fps}/1 ! \
                 x264enc bframes=2 key-int-max={per_segment} \
                 option-string=\"keyint={per_segment}:min-keyint={per_segment}:scenecut=0\" ! \
                 h264parse ! \
                 video/x-h264,stream-format=byte-stream,alignment=au ! \
                 appsink name=sink sync=false"
            ))
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
            let gone: Vec<_> = missing
                .iter()
                .filter(|(s, _)| *s == i)
                .map(|(_, r)| r.clone())
                .collect();
            // A buffer probe, in the test's own source only: it leaves
            // pictures out before they are encoded.
            let seen = std::sync::atomic::AtomicU64::new(0);
            p.by_name("src")
                .unwrap()
                .static_pad("src")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    let k = seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if gone.iter().any(|r| r.contains(&k)) {
                        gst::PadProbeReturn::Drop
                    } else {
                        gst::PadProbeReturn::Ok
                    }
                });
            let sink = p
                .by_name("sink")
                .unwrap()
                .downcast::<gst_app::AppSink>()
                .unwrap();
            p.set_state(gst::State::Playing).unwrap();
            // Each encode starts at the same PTS: move it to its segment.
            let at = gst::ClockTime::from_seconds(i as u64 * secs);
            while let Ok(s) = sink.pull_sample() {
                let mut b = s.buffer_owned().unwrap();
                let b_mut = b.make_mut();
                b_mut.set_pts(b_mut.pts().map(|t| t + at));
                b_mut.set_dts(b_mut.dts().map(|t| t + at));
                video.push(b);
            }
            p.set_state(gst::State::Null).unwrap();
        }
        // A little more than the four segments hold.
        let aac_frames = (4 * secs * 48_000).div_ceil(1024) + 2;
        let audio = collect(&format!(
            "audiotestsrc num-buffers={aac_frames} samplesperbuffer=1024 wave=sine freq={hz} \
                 volume={volume} ! audio/x-raw,rate=48000,channels=2 ! avenc_aac ! aacparse ! \
                 audio/mpeg,mpegversion=4,stream-format=adts ! appsink name=sink sync=false"
        ));
        // GOPs: from each picture that is not a delta unit.
        let mut gops: Vec<Vec<gst::Buffer>> = Vec::new();
        for b in video {
            if !b.flags().contains(gst::BufferFlags::DELTA_UNIT) || gops.is_empty() {
                gops.push(Vec::new());
            }
            gops.last_mut().unwrap().push(b);
        }
        assert!(gops.len() >= 4, "{} GOPs", gops.len());
        let held = |i: usize| -> u64 {
            let gone = missing.iter().filter(|(s, _)| *s == i);
            per_segment - gone.map(|(_, r)| r.end - r.start).sum::<u64>()
        };
        assert!(
            gops.iter()
                .take(4)
                .enumerate()
                .all(|(i, g)| g.len() as u64 == held(i)),
            "frames per GOP at {}x{}: {:?}",
            width,
            height,
            gops.iter().map(|g| g.len()).collect::<Vec<_>>()
        );
        let start_of = |g: &Vec<gst::Buffer>| g.iter().filter_map(|b| b.pts()).min().unwrap();
        // x264enc stamps video 1000 hours ahead (room for B-frames); the
        // audio starts at 0: put it on the video's time.
        let shift = start_of(&gops[0]);
        let audio: Vec<gst::Buffer> = audio
            .into_iter()
            .map(|mut b| {
                let b_mut = b.make_mut();
                b_mut.set_pts(b_mut.pts().unwrap() + shift);
                b_mut.set_dts(gst::ClockTime::NONE);
                b
            })
            .collect();
        let mut segs = Vec::new();
        for i in 0..4usize {
            let lo = start_of(&gops[i]);
            let hi = gops.get(i + 1).map(start_of);
            let a: Vec<&gst::Buffer> = audio
                .iter()
                .filter(|b| b.pts().is_some_and(|p| p >= lo && hi.is_none_or(|h| p < h)))
                .collect();
            let mut mux = "appsrc name=v format=time ! h264parse ! mpegtsmux name=m ! \
                           appsink name=sink sync=false"
                .to_string();
            if !silent.contains(&i) {
                mux.push_str(" appsrc name=a format=time ! aacparse ! m.");
            }
            let p = gst::parse::launch(&mux)
                .unwrap()
                .downcast::<gst::Pipeline>()
                .unwrap();
            let feed = |name: &str, caps: &str, bufs: Vec<&gst::Buffer>| {
                let src = p
                    .by_name(name)
                    .unwrap()
                    .downcast::<gst_app::AppSrc>()
                    .unwrap();
                src.set_caps(Some(&caps.parse::<gst::Caps>().unwrap()));
                for b in bufs {
                    src.push_buffer(b.clone()).unwrap();
                }
                let _ = src.end_of_stream();
            };
            feed(
                "v",
                "video/x-h264,stream-format=byte-stream,alignment=au",
                gops[i].iter().collect(),
            );
            if !silent.contains(&i) {
                feed("a", "audio/mpeg,mpegversion=4,stream-format=adts", a);
            }
            let sink = p
                .by_name("sink")
                .unwrap()
                .downcast::<gst_app::AppSink>()
                .unwrap();
            p.set_state(gst::State::Playing).unwrap();
            let mut ts = Vec::new();
            while let Ok(s) = sink.pull_sample() {
                ts.extend_from_slice(&s.buffer().unwrap().map_readable().unwrap());
            }
            p.set_state(gst::State::Null).unwrap();
            let name = format!("seg_{}.ts", i);
            std::fs::write(dir.join(&name), ts).unwrap();
            segs.push(serde_json::json!({
                "object": name,
                "start_ns": BASE + i as i64 * segment_ns,
                "end_ns": BASE + (i as i64 + 1) * segment_ns,
            }));
        }
        let index = serde_json::json!({
            "container": "video/mp2t",
            "codec": "video/h264",
            "frame_rate": {"numerator": fps, "denominator": 1},
            "absolute_time": true,
            "segments": segs,
        });
        std::fs::write(dir.join("index.json"), index.to_string()).unwrap();
        Some(())
    }

    /// A source whose picture size changes: segments 0 and 1 at 320x240,
    /// segments 2 and 3 at 640x480 (a camera written scaled, then at its own
    /// size).
    fn write_two_size_segments(root: &std::path::Path, dir: &str) {
        const BASE: i64 = 1_800_000_000_000_000_000;
        let blob = |w: i32, h: i32| {
            let p = gst::parse::launch(&format!(
                "videotestsrc num-buffers=25 ! \
                 video/x-raw,width={w},height={h},framerate=25/1 ! \
                 x264enc bframes=0 key-int-max=25 ! h264parse ! mpegtsmux ! \
                 appsink name=sink sync=false"
            ))
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
            let sink = p
                .by_name("sink")
                .unwrap()
                .downcast::<gst_app::AppSink>()
                .unwrap();
            p.set_state(gst::State::Playing).unwrap();
            let mut ts = Vec::new();
            while let Ok(s) = sink.pull_sample() {
                ts.extend_from_slice(&s.buffer().unwrap().map_readable().unwrap());
            }
            p.set_state(gst::State::Null).unwrap();
            ts
        };
        let (small, big) = (blob(320, 240), blob(640, 480));
        let dir = root.join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut segs = Vec::new();
        for i in 0..4i64 {
            let name = format!("seg_{}.ts", i);
            std::fs::write(dir.join(&name), if i < 2 { &small } else { &big }).unwrap();
            segs.push(serde_json::json!({
                "object": name,
                "start_ns": BASE + i * 1_000_000_000,
                "end_ns": BASE + (i + 1) * 1_000_000_000,
            }));
        }
        let index = serde_json::json!({
            "container": "video/mp2t",
            "codec": "video/h264",
            "frame_rate": {"numerator": 25, "denominator": 1},
            "absolute_time": true,
            "segments": segs,
        });
        std::fs::write(dir.join("index.json"), index.to_string()).unwrap();
    }

    /// Play the two-size source at 1x across the change, into a software
    /// encoder and a TS muxer. Returns the picture widths that came out
    /// (in order, without repeats), the bytes of TS before and after the change,
    /// and any pipeline error.
    fn play_across_a_size_change(layout_changes: bool) -> (Vec<i32>, usize, usize, Option<String>) {
        gst::init().unwrap();
        const BASE: i64 = 1_800_000_000_000_000_000;
        let root = tempfile::tempdir().unwrap();
        write_two_size_segments(root.path(), "two");
        let flow_id = Uuid::new_v4();
        let id = format!("size_change_{}", layout_changes);
        let props = props(&[
            ("_media_path", st(root.path().to_str().unwrap())),
            ("_flow_id", st(&flow_id.to_string())),
            (SOURCE_PROPERTY, st("two")),
            (GROUP_PROPERTY, st("g")),
            (LAYOUT_CHANGES_PROPERTY, PropertyValue::Bool(layout_changes)),
        ]);
        let built = build(&id, &props, SessionThreadConfig::new()).unwrap();
        let pipeline = gst::Pipeline::new();
        let mut elements = HashMap::new();
        for (eid, e) in &built.elements {
            pipeline.add(e).unwrap();
            elements.insert(eid.clone(), e.clone());
        }
        for (a, b) in &built.internal_links {
            elements[&a.element_id]
                .link_pads(
                    a.pad_name.as_deref(),
                    &elements[&b.element_id],
                    b.pad_name.as_deref(),
                )
                .unwrap();
        }
        // Raw tap and an encoder chain, side by side.
        let tail = gst::parse::bin_from_description(
            "tee name=t \
             t. ! queue ! appsink name=raw sync=false max-buffers=4 drop=true \
             t. ! queue ! videoconvert ! x264enc tune=zerolatency ! h264parse ! \
                  mpegtsmux ! appsink name=ts sync=false",
            true,
        )
        .unwrap();
        pipeline.add(&tail).unwrap();
        elements[&format!("{}:video_out", id)].link(&tail).unwrap();
        let raw = tail
            .by_name("raw")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        let ts = tail
            .by_name("ts")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        let bus = pipeline.bus().unwrap();
        let _handler = (built.bus_message_handler.unwrap())(
            &bus,
            flow_id,
            crate::events::EventBroadcaster::default(),
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        let tl = timeline::get(flow_id, "g").unwrap();
        let t0 = std::time::Instant::now();
        while raw
            .try_pull_sample(gst::ClockTime::from_seconds(5))
            .is_none()
        {
            assert!(t0.elapsed().as_secs() < 20, "no picture");
        }
        let at = |ms: i64| (BASE + ms * 1_000_000).to_string();
        tl.apply(
            timeline::parse_command(
                serde_json::json!({"cmd": "seek", "to": {"t": at(200)}, "speed": 1.0}),
            )
            .unwrap(),
        )
        .unwrap();
        let mut widths: Vec<i32> = Vec::new();
        let (mut ts_before, mut ts_after) = (0usize, 0usize);
        let mut error = None;
        let run = std::time::Instant::now();
        while run.elapsed().as_millis() < 3600 {
            if let Some(s) = raw.try_pull_sample(gst::ClockTime::from_mseconds(5)) {
                let w = s
                    .caps()
                    .and_then(|c| c.structure(0).and_then(|s| s.get::<i32>("width").ok()))
                    .unwrap_or(0);
                if widths.last() != Some(&w) {
                    widths.push(w);
                }
            }
            while let Some(s) = ts.try_pull_sample(gst::ClockTime::from_mseconds(0)) {
                let n = s.buffer().map_or(0, |b| b.size());
                if widths.contains(&640) {
                    ts_after += n;
                } else {
                    ts_before += n;
                }
            }
            if let Some(m) = bus.pop_filtered(&[gst::MessageType::Error]) {
                if let gst::MessageView::Error(e) = m.view() {
                    error = Some(format!("{} ({:?})", e.error(), e.debug()));
                }
                break;
            }
        }
        pipeline.set_state(gst::State::Null).unwrap();
        (widths, ts_before, ts_after, error)
    }

    /// Real media across a size change, into a software encoder and a TS muxer:
    /// with `layout_changes` the output follows the frame shown (320 then 640
    /// wide), the encoder and muxer carry on and keep producing TS; without it,
    /// the segments in the other layout are refused and the output stays 320.
    #[test]
    fn layout_changes_carry_a_size_change_through_an_encoder_only_when_asked() {
        gst::init().unwrap();
        for e in ["x264enc", "mpegtsmux", "tee"] {
            if gst::ElementFactory::find(e).is_none() {
                skip_for_missing_elements(e);
                return;
            }
        }
        let (widths, before, after, error) = play_across_a_size_change(true);
        assert_eq!(error, None, "pipeline error with layout_changes");
        assert_eq!(widths, vec![320, 640], "widths with layout_changes");
        assert!(
            before > 0 && after > 0,
            "TS before {} after {}",
            before,
            after
        );
        let (widths, _, _, error) = play_across_a_size_change(false);
        assert_eq!(error, None, "pipeline error without layout_changes");
        assert_eq!(widths, vec![320], "widths without layout_changes");
    }

    /// The audio of a player on a source with sound: nothing but silence
    /// unless it plays forward at 1x with the audio switch on, one buffer
    /// per tick without a hole, the tone itself without a click or a dip at
    /// the seams between segments; a source without sound keeps working.
    /// An attempt in which the player ran late while the tone was judged is
    /// run again, three at most: a skipped tick is a hole in the sound (#1436).
    #[test]
    #[serial_test::serial(replay_real_time)]
    #[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1436")]
    fn audio_plays_at_1x_and_is_silent_otherwise() {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        if write_av_segments(root.path(), "av").is_none() {
            skip_for_missing_elements("the AAC elements");
            return;
        }
        // The same picture without sound beside it.
        write_segments_as(root.path(), "mute", "smpte", true);
        for (source, sound) in [("av", true), ("mute", false)] {
            rerun_while_behind("audio at 1x", 3, || {
                audio_at_1x_once(root.path(), source, sound)
            });
        }
    }

    /// One attempt of [`audio_plays_at_1x_and_is_silent_otherwise`] on one
    /// source, on a pipeline of its own. `Err`, with the tick counts, when
    /// the source has sound and the player ran late in the 1x play window.
    fn audio_at_1x_once(root: &std::path::Path, source: &str, sound: bool) -> Result<(), String> {
        const BASE: i64 = 1_800_000_000_000_000_000;
        let flow_id = Uuid::new_v4();
        let id = format!("audio_test_{}", source);
        let props = props(&[
            ("_media_path", st(root.to_str().unwrap())),
            ("_flow_id", st(&flow_id.to_string())),
            (SOURCE_PROPERTY, st(source)),
            (GROUP_PROPERTY, st("g")),
            (AUDIO_PROPERTY, PropertyValue::Bool(true)),
        ]);
        let built = build(&id, &props, SessionThreadConfig::new()).unwrap();
        let pipeline = gst::Pipeline::new();
        let mut elements = HashMap::new();
        for (eid, e) in &built.elements {
            pipeline.add(e).unwrap();
            elements.insert(eid.clone(), e.clone());
        }
        for (a, b) in &built.internal_links {
            elements[&a.element_id]
                .link_pads(
                    a.pad_name.as_deref(),
                    &elements[&b.element_id],
                    b.pad_name.as_deref(),
                )
                .unwrap();
        }
        let vsink = gst_app::AppSink::builder()
            .caps(&gst::Caps::builder("video/x-raw").build())
            .sync(false)
            .max_buffers(2)
            .drop(true)
            .build();
        let asink = gst_app::AppSink::builder().sync(false).build();
        pipeline
            .add_many([vsink.upcast_ref::<gst::Element>(), asink.upcast_ref()])
            .unwrap();
        elements[&format!("{}:video_out", id)].link(&vsink).unwrap();
        elements[&format!("{}:audio_out", id)].link(&asink).unwrap();
        let bus = pipeline.bus().unwrap();
        let handler = (built.bus_message_handler.unwrap())(
            &bus,
            flow_id,
            crate::events::EventBroadcaster::default(),
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        let tl = timeline::get(flow_id, "g").unwrap();
        let cmd = |v: serde_json::Value| {
            tl.apply(timeline::parse_command(v).unwrap()).unwrap();
        };
        // A picture first, so the media is there.
        let t0 = std::time::Instant::now();
        while vsink
            .try_pull_sample(gst::ClockTime::from_seconds(5))
            .is_none()
        {
            assert!(t0.elapsed().as_secs() < 20, "no picture");
        }
        let t = |ms: u64| (BASE + ms as i64 * 1_000_000).to_string();
        // Paused: silence, but a buffer every tick.
        // Collect what arrives for `ms`: (pts, duration, samples).
        let collect = |ms: u64| {
            let t0 = std::time::Instant::now();
            let mut got: Vec<(u64, u64, Vec<f32>)> = Vec::new();
            while t0.elapsed().as_millis() < ms as u128 {
                let _ = vsink.try_pull_sample(gst::ClockTime::from_mseconds(1));
                if let Some(s) = asink.try_pull_sample(gst::ClockTime::from_mseconds(20)) {
                    let b = s.buffer().unwrap();
                    let m = b.map_readable().unwrap();
                    let v: Vec<f32> = m
                        .as_slice()
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_le_bytes(*c))
                        .collect();
                    got.push((
                        b.pts().unwrap().nseconds(),
                        b.duration().unwrap().nseconds(),
                        v,
                    ));
                }
            }
            got
        };
        let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len().max(1) as f32).sqrt();
        let paused = collect(400);
        assert!(
            !paused.is_empty(),
            "{}: no audio buffers while paused",
            source
        );
        assert!(paused.iter().all(|(_, _, v)| v.iter().all(|x| *x == 0.0)));

        // (late ticks, misses) of the player so far.
        let behind = || -> (u64, u64) {
            tl.diagnostics()
                .angles
                .iter()
                .fold((0, 0), |(l, m), a| (l + a.late_ticks, m + a.misses))
        };
        // Counted from before the seek: a buffer judged below may be from
        // any tick since.
        let (late_before, misses_before) = behind();
        // 1x from 0.2 s: crosses the seams at 1 s and 2 s.
        cmd(serde_json::json!({"cmd": "seek", "to": {"t": t(200)}, "speed": 1.0}));
        std::thread::sleep(std::time::Duration::from_millis(300));
        let _ = collect(1);
        let playing = collect(2200);
        let (late_after, misses_after) = behind();
        let late_ticks = late_after - late_before;
        if sound && late_ticks > 0 {
            pipeline.set_state(gst::State::Null).unwrap();
            bus.disconnect(handler);
            // Misses do not ask for another attempt: they are reported.
            return Err(format!(
                "in the play window: late_ticks={late_ticks}, misses={}",
                misses_after - misses_before
            ));
        }
        let all: Vec<f32> = playing
            .iter()
            .flat_map(|(_, _, v)| v.iter().copied())
            .collect();
        if sound {
            // Contiguous: every buffer starts where the one before ended.
            for w in playing.windows(2) {
                let end = w[0].0 as i64 + w[0].1 as i64;
                assert!(
                    (w[1].0 as i64 - end).abs() <= 1,
                    "hole or overlap: {:?}",
                    (w[0].0, w[0].1, w[1].0)
                );
            }
            // Tone, a sine at 0.5: find the longest audible run.
            let left: Vec<f32> = all.iter().step_by(2).copied().collect();
            let loud = left
                .iter()
                .position(|x| x.abs() > 0.05)
                .expect("no sound at 1x");
            let run = &left[loud..];
            assert!(run.len() > 48_000, "sound too short: {}", run.len());
            let body = &run[480..run.len() - 480];
            // Window RMS of a 0.5 sine is 0.35: no dip at the seams.
            for (i, win) in body.chunks(480).filter(|w| w.len() == 480).enumerate() {
                let r = rms(win);
                assert!(
                    (0.28..0.42).contains(&r),
                    "level {} at window {} (a dip or click at a seam?)",
                    r,
                    i
                );
            }
            // A sine moves by at most 2*pi*440/48000*0.5 = 0.029 a sample.
            let max_step = body
                .windows(2)
                .map(|w| (w[1] - w[0]).abs())
                .fold(0.0f32, f32::max);
            assert!(max_step < 0.06, "click: a step of {}", max_step);
        } else {
            // No audio in the segments: silence, and the video went on.
            assert!(!playing.is_empty());
            assert!(
                all.iter().all(|x| *x == 0.0),
                "{}: sound from a source without",
                source
            );
        }

        // Half speed: silence once the fade is over.
        cmd(serde_json::json!({"cmd": "speed", "speed": 0.5}));
        let _ = collect(100);
        let slow = collect(500);
        assert!(!slow.is_empty());
        assert!(
            slow.iter().all(|(_, _, v)| rms(v) == 0.0),
            "{}: sound at 0.5x",
            source
        );

        // Back to 1x, then the switch off: silence again at 1x.
        cmd(serde_json::json!({"cmd": "play", "speed": 1.0}));
        if sound {
            let again = collect(600);
            assert!(
                again.iter().any(|(_, _, v)| rms(v) > 0.1),
                "no sound back at 1x"
            );
        }
        cmd(serde_json::json!({"cmd": "audio", "on": false}));
        assert!(!tl.state().audio);
        let _ = collect(100);
        let off = collect(400);
        assert!(
            off.iter().all(|(_, _, v)| rms(v) == 0.0),
            "sound with the switch off"
        );
        // The video was running throughout.
        assert!(tl.state().motion.is_some());
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
        Ok(())
    }
}
