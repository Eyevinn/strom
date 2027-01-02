//! EFP over SRT output block builder.
//!
//! This block muxes multiple video and audio streams into EFP (Elastic Frame Protocol)
//! and outputs via SRT (Secure Reliable Transport).
//!
//! Features:
//! - Dynamic parser insertion for video (h264parse/h265parse with config-interval=1)
//! - Dynamic audio chain: supports raw audio (encodes to Opus) and encoded formats
//! - Configurable inputs: 1 video input + 1-32 audio inputs (default: 1 audio)
//! - Optional embedded-data inputs carried on EFP's `embed_%u` pads (default: 0)
//! - SRT with auto-reconnect and configurable latency
//! - Configurable MTU for EFP fragmentation
//!
//! Input handling:
//! - Video: Dynamically detects codec (H.264, H.265) and inserts appropriate parser
//!   - Parser uses config-interval=1 for SPS/PPS insertion at every keyframe
//! - Audio: Dynamically detects format and inserts appropriate chain
//!   - Raw audio (audio/x-raw): audioconvert -> audioresample -> opusenc -> opusparse
//!   - Opus (audio/x-opus): opusparse
//!   - Other encoded formats: passed directly to efpmux (tagged as private data)
//!
//! Pipeline structure:
//! ```text
//! Video (encoded) -> identity -> [dynamic: h264parse/h265parse] -> efpmux -> srtsink
//! Audio (raw)     -> identity -> [dynamic: audioconvert -> audioresample -> opusenc -> opusparse] -> efpmux
//! Audio (opus)    -> identity -> [dynamic: opusparse] -> efpmux
//! Audio (other)   -> identity -> efpmux
//! ```

use super::refusal::{refuse_input, video_refusal};
use crate::blocks::{BlockBuildContext, BlockBuildError, BlockBuildResult, BlockBuilder};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use strom_types::srt_relay::redact_srt_uri;
use strom_types::{block::*, element::ElementPadRef, PropertyValue, *};
use tracing::{debug, error, info, warn};

/// Block definition id; also selects the block's role on the SRT relay.
const BLOCK_DEFINITION_ID: &str = "builtin.efpsrt_output";

const BLOCK_NAME: &str = "EFP/SRT Output";

/// Read a track-count property, returning `None` when it is absent, not a
/// number, or negative, so the caller applies its own default.
///
/// `usize::try_from` rather than `as usize`: every track count feeds a
/// `for i in 0..n` loop that allocates an element per iteration, and a negative
/// `Int` cast with `as` becomes `usize::MAX`.
pub fn track_count(properties: &HashMap<String, PropertyValue>, name: &str) -> Option<usize> {
    properties.get(name).and_then(|v| match v {
        PropertyValue::UInt(u) => usize::try_from(*u).ok(),
        PropertyValue::Int(i) => usize::try_from(*i).ok(),
        _ => None,
    })
}

/// The suffix of a video track's element names, matching the internal element
/// ids `get_external_pads` gives the video pads: none for a single track
/// (`video_input`), `_{index}` otherwise (`video_input_0`, `video_input_1`, ...).
fn video_track_suffix(num_video_tracks: usize, index: usize) -> String {
    if num_video_tracks == 1 {
        String::new()
    } else {
        format!("_{}", index)
    }
}

/// EFP/SRT Output block builder.
pub struct EfpSrtOutputBuilder;

impl BlockBuilder for EfpSrtOutputBuilder {
    fn get_external_pads(
        &self,
        properties: &HashMap<String, PropertyValue>,
    ) -> Option<ExternalPads> {
        let num_video_tracks = track_count(properties, "num_video_tracks").unwrap_or(1);

        let num_audio_tracks = track_count(properties, "num_audio_tracks").unwrap_or(1);

        let num_data_tracks = track_count(properties, "num_data_tracks").unwrap_or(0);

        let mut inputs = Vec::new();

        for i in 0..num_video_tracks {
            inputs.push(ExternalPad {
                label: Some(format!("V{}", i)),
                name: if num_video_tracks == 1 {
                    "video_in".to_string()
                } else {
                    format!("video_in_{}", i)
                },
                media_type: MediaType::Video,
                internal_element_id: format!(
                    "video_input{}",
                    video_track_suffix(num_video_tracks, i)
                ),
                internal_pad_name: "sink".to_string(),
            });
        }

        for i in 0..num_audio_tracks {
            inputs.push(ExternalPad {
                label: Some(format!("A{}", i)),
                name: format!("audio_in_{}", i),
                media_type: MediaType::Audio,
                internal_element_id: format!("audio_input_{}", i),
                internal_pad_name: "sink".to_string(),
            });
        }

        for i in 0..num_data_tracks {
            inputs.push(ExternalPad {
                label: Some(format!("D{}", i)),
                name: format!("data_in_{}", i),
                media_type: MediaType::Generic,
                internal_element_id: format!("data_input_{}", i),
                internal_pad_name: "sink".to_string(),
            });
        }

        Some(ExternalPads {
            inputs,
            outputs: vec![],
        })
    }

    fn build(
        &self,
        instance_id: &str,
        properties: &HashMap<String, PropertyValue>,
        ctx: &BlockBuildContext,
    ) -> Result<BlockBuildResult, BlockBuildError> {
        info!("Building EFP/SRT Output block instance: {}", instance_id);

        let srt_uri = properties
            .get("srt_uri")
            .and_then(|v| match v {
                PropertyValue::String(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_else(|| DEFAULT_SRT_OUTPUT_URI.to_string());
        super::srt_uri_check::check_srt_uri_query("srt_uri", &srt_uri)?;
        // `srt+relay://<id>` dials out to the configured SRT relay.
        let srt_uri = ctx.resolve_srt_uri(instance_id, &srt_uri, BLOCK_DEFINITION_ID)?;

        let latency = properties
            .get("latency")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as i32),
                PropertyValue::Int(i) => Some(*i as i32),
                _ => None,
            })
            .unwrap_or(DEFAULT_SRT_LATENCY_MS);

        let wait_for_connection = properties
            .get("wait_for_connection")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(DEFAULT_SRT_WAIT_FOR_CONNECTION);

        let auto_reconnect = properties
            .get("auto_reconnect")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(DEFAULT_SRT_AUTO_RECONNECT);

        let sync = properties
            .get("sync")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(false);

        let mtu = properties
            .get("mtu")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as u32),
                PropertyValue::Int(i) => Some(*i as u32),
                _ => None,
            })
            .unwrap_or(DEFAULT_EFP_MTU);

        let num_video_tracks = track_count(properties, "num_video_tracks").unwrap_or(1);

        let num_audio_tracks = track_count(properties, "num_audio_tracks").unwrap_or(1);

        let num_data_tracks = track_count(properties, "num_data_tracks").unwrap_or(0);

        // Create efpmux
        let mux_id = format!("{}:efpmux", instance_id);
        let mux = gst::ElementFactory::make("efpmux")
            .name(&mux_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("efpmux: {}", e)))?;

        mux.set_property("mtu", mtu);
        info!("EFP muxer configured: mtu={}", mtu);

        // Create srtsink
        let sink_id = format!("{}:srtsink", instance_id);
        crate::gst::srt_keepalive::ensure();
        let srtsink = gst::ElementFactory::make("srtsink")
            .name(&sink_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("srtsink: {}", e)))?;

        srtsink.set_property("uri", &srt_uri);
        srtsink.set_property("latency", latency);
        srtsink.set_property("wait-for-connection", wait_for_connection);

        let has_auto_reconnect = srtsink.has_property("auto-reconnect");
        if has_auto_reconnect {
            srtsink.set_property("auto-reconnect", auto_reconnect);
        }

        srtsink.set_property("sync", sync);
        srtsink.set_property("qos", true);
        // async=false: don't block pipeline preroll waiting for the first buffer.
        // In listener mode without a connected client, the sink would otherwise
        // hold PAUSED->PLAYING indefinitely. Matches mpegtssrt and WHEP/WHIP/AES67 sinks.
        srtsink.set_property("async", false);

        if has_auto_reconnect {
            info!(
                "SRT sink configured: uri={}, latency={}ms, wait={}, auto-reconnect={}, sync={}, qos=true",
                redact_srt_uri(&srt_uri), latency, wait_for_connection, auto_reconnect, sync
            );
        } else {
            info!(
                "SRT sink configured: uri={}, latency={}ms, wait={}, sync={}, qos=true (auto-reconnect not available)",
                redact_srt_uri(&srt_uri), latency, wait_for_connection, sync
            );
        }

        // Embedded-data inputs. Unlike video and audio these need no codec
        // detection, so the embed pad is requested up front instead of from a
        // caps probe. Addressing is caps-driven: efpmux takes `stream-id` and
        // `data-type` from the caps on this pad, so the caller sends
        // application/x-efp-embedded caps carrying both. Embedded data is
        // prepended to the next frame of the media stream with the same
        // `stream-id`, so data addressed to a stream that carries no media
        // never leaves the muxer.
        let mut data_elements = Vec::new();
        let mut data_links = Vec::new();
        for i in 0..num_data_tracks {
            let data_input_id = format!("{}:data_input_{}", instance_id, i);
            let data_input = gst::ElementFactory::make("identity")
                .name(&data_input_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("data identity {}: {}", i, e))
                })?;

            let pad_template = mux.pad_template("embed_%u").ok_or_else(|| {
                BlockBuildError::ElementCreation(
                    "efpmux has no embed_%u pad template (requires gst-plugin-efp >= 0.3.0)"
                        .to_string(),
                )
            })?;

            // Name the pad explicitly: efpmux's default name is derived from the
            // caps stream-id, which is still 0 at request time, so every track
            // would ask for embed_0 and the second request would fail.
            let embed_pad = mux
                .request_pad(&pad_template, Some(&format!("embed_{}", i)), None)
                .ok_or_else(|| {
                    BlockBuildError::ElementCreation(format!(
                        "failed to request embed pad {} from efpmux",
                        i
                    ))
                })?;

            // Report the link instead of making it here. `gst_bin_add` drops any
            // link whose peer is outside the bin, and the pipeline builder adds
            // every element this returns before it links anything, so a link
            // made now is silently gone by the time data flows. The video and
            // audio chains do not hit this because they link from caps probes,
            // by which time everything is already in the pipeline.
            data_links.push((
                ElementPadRef::pad(&data_input_id, "src"),
                ElementPadRef::pad(&mux_id, embed_pad.name().as_str()),
            ));

            info!(
                "EFP data input {}: will link to efpmux ({})",
                i,
                embed_pad.name()
            );

            data_elements.push((data_input_id, data_input));
        }

        let mut internal_links = data_links;
        let mux_weak = mux.downgrade();
        let mut elements = vec![(mux_id.clone(), mux), (sink_id.clone(), srtsink.clone())];
        elements.extend(data_elements);

        // Create one video input chain per track, with dynamic parser insertion.
        // The element names must match `get_external_pads`: a flow link to a
        // video pad resolves to the element named there, and one that names a
        // missing element waits in the pending links forever, with no error.
        for i in 0..num_video_tracks {
            let suffix = video_track_suffix(num_video_tracks, i);
            let video_input_id = format!("{}:video_input{}", instance_id, suffix);
            let video_input = gst::ElementFactory::make("identity")
                .name(&video_input_id)
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("video identity: {}", e)))?;

            let mux_weak_clone = mux_weak.clone();
            let instance_id_clone = instance_id.to_string();
            let parser_inserted = Arc::new(AtomicBool::new(false));

            if let Some(src_pad) = video_input.static_pad("src") {
                src_pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |pad, info| {
                    let event = match &info.data {
                        Some(gst::PadProbeData::Event(event)) => event,
                        _ => return gst::PadProbeReturn::Ok,
                    };

                    if event.type_() != gst::EventType::Caps {
                        return gst::PadProbeReturn::Ok;
                    }

                    if parser_inserted.swap(true, Ordering::SeqCst) {
                        return gst::PadProbeReturn::Ok;
                    }

                    let caps = match event.view() {
                        gst::EventView::Caps(caps_event) => caps_event.caps().to_owned(),
                        _ => return gst::PadProbeReturn::Ok,
                    };

                    let structure = match caps.structure(0) {
                        Some(s) => s,
                        None => {
                            error!("EFPSRT {}: No structure in video caps", instance_id_clone);
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let caps_name = structure.name().to_string();
                    debug!(
                        "EFPSRT {}: Video caps detected: {}",
                        instance_id_clone, caps_name
                    );

                    let (parser_factory, parser_name) = if caps_name == "video/x-h264" {
                        ("h264parse", "h264parse")
                    } else if caps_name == "video/x-h265" {
                        ("h265parse", "h265parse")
                    } else {
                        if let Some(input) = pad.parent_element() {
                            refuse_input(
                                &input,
                                &video_refusal(BLOCK_NAME, "H.264 or H.265", &caps_name),
                            );
                        }
                        return gst::PadProbeReturn::Ok;
                    };

                    let mux = match mux_weak_clone.upgrade() {
                        Some(m) => m,
                        None => {
                            error!("EFPSRT {}: mux element no longer exists", instance_id_clone);
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let pipeline = match mux.parent() {
                        Some(p) => p,
                        None => {
                            error!("EFPSRT {}: mux has no parent", instance_id_clone);
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let bin = match pipeline.downcast::<gst::Bin>() {
                        Ok(b) => b,
                        Err(_) => {
                            error!("EFPSRT {}: parent is not a Bin", instance_id_clone);
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let parser_element_name =
                        format!("{}:video_parser{}", instance_id_clone, suffix);
                    let parser = match gst::ElementFactory::make(parser_factory)
                        .name(&parser_element_name)
                        .property("config-interval", 1i32)
                        .build()
                    {
                        Ok(p) => p,
                        Err(e) => {
                            error!(
                                "EFPSRT {}: Failed to create {}: {}",
                                instance_id_clone, parser_factory, e
                            );
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    info!(
                        "EFPSRT {}: Inserting {} with config-interval=1 for video stream",
                        instance_id_clone, parser_name
                    );

                    if let Err(e) = bin.add(&parser) {
                        error!(
                            "EFPSRT {}: Failed to add parser to bin: {}",
                            instance_id_clone, e
                        );
                        return gst::PadProbeReturn::Ok;
                    }

                    if let Err(e) = parser.sync_state_with_parent() {
                        error!(
                            "EFPSRT {}: Failed to sync parser state: {}",
                            instance_id_clone, e
                        );
                        return gst::PadProbeReturn::Ok;
                    }

                    let parser_sink = match parser.static_pad("sink") {
                        Some(p) => p,
                        None => {
                            error!("EFPSRT {}: Parser has no sink pad", instance_id_clone);
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let parser_src = match parser.static_pad("src") {
                        Some(p) => p,
                        None => {
                            error!("EFPSRT {}: Parser has no src pad", instance_id_clone);
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    // Request a sink pad from efpmux
                    let pad_template = match mux.pad_template("sink_%u") {
                        Some(t) => t,
                        None => {
                            error!(
                                "EFPSRT {}: efpmux has no sink_%u pad template",
                                instance_id_clone
                            );
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let mux_sink = match mux.request_pad(&pad_template, None, None) {
                        Some(p) => p,
                        None => {
                            error!(
                                "EFPSRT {}: Failed to request pad from efpmux",
                                instance_id_clone
                            );
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    if let Err(e) = pad.link(&parser_sink) {
                        error!(
                            "EFPSRT {}: Failed to link identity to parser: {:?}",
                            instance_id_clone, e
                        );
                        return gst::PadProbeReturn::Ok;
                    }

                    if let Err(e) = parser_src.link(&mux_sink) {
                        error!(
                            "EFPSRT {}: Failed to link parser to mux: {:?}",
                            instance_id_clone, e
                        );
                        return gst::PadProbeReturn::Ok;
                    }

                    info!(
                        "EFPSRT {}: Video chain linked: identity -> {} -> efpmux ({})",
                        instance_id_clone,
                        parser_name,
                        mux_sink.name()
                    );

                    gst::PadProbeReturn::Ok
                });
            }

            info!(
                "Video input {}: dynamic parser insertion enabled (H.264/H.265 with config-interval=1)",
                i
            );

            elements.push((video_input_id, video_input));
        }

        // Create audio input chains with dynamic linking
        // Supported audio formats:
        // - audio/x-raw -> audioconvert -> audioresample -> opusenc -> opusparse -> efpmux
        // - audio/x-opus -> opusparse -> efpmux
        // - Other encoded formats -> efpmux directly (tagged as private data)
        for i in 0..num_audio_tracks {
            let audio_input_id = format!("{}:audio_input_{}", instance_id, i);
            let audio_input = gst::ElementFactory::make("identity")
                .name(&audio_input_id)
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("audio identity: {}", e)))?;

            let mux_weak_clone = mux_weak.clone();
            let instance_id_clone = instance_id.to_string();
            let audio_chain_inserted = Arc::new(AtomicBool::new(false));
            let track_index = i;

            if let Some(src_pad) = audio_input.static_pad("src") {
                src_pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |pad, info| {
                    let event = match &info.data {
                        Some(gst::PadProbeData::Event(event)) => event,
                        _ => return gst::PadProbeReturn::Ok,
                    };

                    if event.type_() != gst::EventType::Caps {
                        return gst::PadProbeReturn::Ok;
                    }

                    if audio_chain_inserted.swap(true, Ordering::SeqCst) {
                        return gst::PadProbeReturn::Ok;
                    }

                    let caps = match event.view() {
                        gst::EventView::Caps(caps_event) => caps_event.caps().to_owned(),
                        _ => return gst::PadProbeReturn::Ok,
                    };

                    let structure = match caps.structure(0) {
                        Some(s) => s,
                        None => {
                            error!(
                                "EFPSRT {}: No structure in audio caps (track {})",
                                instance_id_clone, track_index
                            );
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let caps_name = structure.name().to_string();
                    debug!(
                        "EFPSRT {}: Audio caps detected (track {}): {}",
                        instance_id_clone, track_index, caps_name
                    );

                    let mux = match mux_weak_clone.upgrade() {
                        Some(m) => m,
                        None => {
                            error!("EFPSRT {}: mux element no longer exists", instance_id_clone);
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let pipeline = match mux.parent() {
                        Some(p) => p,
                        None => {
                            error!("EFPSRT {}: mux has no parent", instance_id_clone);
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let bin = match pipeline.downcast::<gst::Bin>() {
                        Ok(b) => b,
                        Err(_) => {
                            error!("EFPSRT {}: parent is not a Bin", instance_id_clone);
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let result = if caps_name == "audio/x-raw" {
                        let channels = structure.get::<i32>("channels").unwrap_or(2).max(1);
                        if channels > 8 {
                            // opusenc tops out at 8 channels via Vorbis-family mapping; beyond
                            // that we'd need explicit channel-mapping-family=255 wiring on every
                            // hop. Multi-channel SDI ingest is better served by splitting into
                            // stereo pairs upstream — until that exists, fall back to private-data.
                            warn!(
                                "EFPSRT {}: audio track {} has {} channels (> 8); skipping opus encode and routing as private data. \
                                 Receiver must understand the raw caps.",
                                instance_id_clone, track_index, channels
                            );
                            build_direct_audio_chain(&mux, pad, &instance_id_clone, track_index)
                        } else {
                            build_raw_audio_chain(
                                &bin,
                                &mux,
                                pad,
                                &instance_id_clone,
                                track_index,
                                channels,
                            )
                        }
                    } else if caps_name == "audio/x-opus" {
                        build_opus_passthrough_chain(
                            &bin,
                            &mux,
                            pad,
                            &instance_id_clone,
                            track_index,
                        )
                    } else {
                        // Other encoded formats: link directly to efpmux (private data)
                        build_direct_audio_chain(&mux, pad, &instance_id_clone, track_index)
                    };

                    if let Err(e) = result {
                        error!(
                            "EFPSRT {}: Failed to build audio chain (track {}): {}",
                            instance_id_clone, track_index, e
                        );
                    }

                    gst::PadProbeReturn::Ok
                });
            }

            info!(
                "Audio input {}: dynamic chain insertion enabled (raw->Opus, Opus passthrough, direct)",
                i
            );

            elements.push((audio_input_id, audio_input));
        }

        // Link mux to sink; a caller gets a leaky queue in between (#1259).
        super::srt_sink::link_mux_to_srtsink(
            instance_id,
            &mux_id,
            &sink_id,
            &srtsink,
            &mut elements,
            &mut internal_links,
        )?;

        info!(
            "Created EFP/SRT block with {} video track(s), {} audio chain(s) and {} data track(s)",
            num_video_tracks, num_audio_tracks, num_data_tracks
        );

        Ok(BlockBuildResult {
            elements,
            internal_links,
            bus_message_handler: None,
            pad_properties: HashMap::new(),
        })
    }
}

/// Build audio chain for raw audio input: audioconvert -> audioresample -> opusenc -> opusparse -> mux
fn build_raw_audio_chain(
    bin: &gst::Bin,
    mux: &gst::Element,
    identity_src_pad: &gst::Pad,
    instance_id: &str,
    track_index: usize,
    channels: i32,
) -> Result<(), String> {
    let audioconvert_name = format!("{}:audio_convert_{}", instance_id, track_index);
    let audioresample_name = format!("{}:audio_resample_{}", instance_id, track_index);
    let encoder_name = format!("{}:audio_encoder_{}", instance_id, track_index);
    let parser_name = format!("{}:audio_parser_{}", instance_id, track_index);

    let audioconvert = gst::ElementFactory::make("audioconvert")
        .name(&audioconvert_name)
        .build()
        .map_err(|e| format!("audioconvert: {}", e))?;

    let audioresample = gst::ElementFactory::make("audioresample")
        .name(&audioresample_name)
        .build()
        .map_err(|e| format!("audioresample: {}", e))?;

    let encoder = gst::ElementFactory::make("opusenc")
        .name(&encoder_name)
        .build()
        .map_err(|e| format!("opusenc: {}", e))?;

    // Apply project Opus defaults. DEFAULT_OPUS_BITRATE is the per-stereo-pair
    // budget; multi-channel inputs scale linearly so a 5.1 source isn't squeezed
    // through the stereo budget. opusenc accepts 500..=512000.
    let pairs = ((channels + 1) / 2).max(1);
    let bitrate = (DEFAULT_OPUS_BITRATE.saturating_mul(pairs)).clamp(500, 512_000);
    encoder.set_property("bitrate", bitrate);
    encoder.set_property("complexity", DEFAULT_OPUS_COMPLEXITY);

    let parser = gst::ElementFactory::make("opusparse")
        .name(&parser_name)
        .build()
        .map_err(|e| format!("opusparse: {}", e))?;

    bin.add_many([&audioconvert, &audioresample, &encoder, &parser])
        .map_err(|e| format!("add elements: {}", e))?;

    audioconvert
        .sync_state_with_parent()
        .map_err(|e| format!("sync audioconvert: {}", e))?;
    audioresample
        .sync_state_with_parent()
        .map_err(|e| format!("sync audioresample: {}", e))?;
    encoder
        .sync_state_with_parent()
        .map_err(|e| format!("sync encoder: {}", e))?;
    parser
        .sync_state_with_parent()
        .map_err(|e| format!("sync parser: {}", e))?;

    let audioconvert_sink = audioconvert
        .static_pad("sink")
        .ok_or("audioconvert has no sink pad")?;
    let parser_src = parser.static_pad("src").ok_or("parser has no src pad")?;

    // Request mux pad
    let pad_template = mux
        .pad_template("sink_%u")
        .ok_or("efpmux has no sink_%u pad template")?;
    let mux_sink = mux
        .request_pad(&pad_template, None, None)
        .ok_or("failed to request pad from efpmux")?;

    // Link chain
    identity_src_pad
        .link(&audioconvert_sink)
        .map_err(|e| format!("link identity -> audioconvert: {:?}", e))?;
    audioconvert
        .link(&audioresample)
        .map_err(|e| format!("link audioconvert -> audioresample: {}", e))?;
    audioresample
        .link(&encoder)
        .map_err(|e| format!("link audioresample -> encoder: {}", e))?;
    encoder
        .link(&parser)
        .map_err(|e| format!("link encoder -> parser: {}", e))?;
    parser_src
        .link(&mux_sink)
        .map_err(|e| format!("link parser -> mux: {:?}", e))?;

    info!(
        "EFPSRT {}: Audio chain linked (track {}): identity -> audioconvert -> audioresample -> opusenc(channels={}, bitrate={} bps, complexity={}) -> opusparse -> efpmux ({})",
        instance_id,
        track_index,
        channels,
        bitrate,
        DEFAULT_OPUS_COMPLEXITY,
        mux_sink.name()
    );

    Ok(())
}

/// Build audio chain for Opus passthrough: opusparse -> mux
fn build_opus_passthrough_chain(
    bin: &gst::Bin,
    mux: &gst::Element,
    identity_src_pad: &gst::Pad,
    instance_id: &str,
    track_index: usize,
) -> Result<(), String> {
    let parser_name = format!("{}:audio_parser_{}", instance_id, track_index);

    let parser = gst::ElementFactory::make("opusparse")
        .name(&parser_name)
        .build()
        .map_err(|e| format!("opusparse: {}", e))?;

    bin.add(&parser).map_err(|e| format!("add parser: {}", e))?;

    parser
        .sync_state_with_parent()
        .map_err(|e| format!("sync parser: {}", e))?;

    let parser_sink = parser.static_pad("sink").ok_or("parser has no sink pad")?;
    let parser_src = parser.static_pad("src").ok_or("parser has no src pad")?;

    let pad_template = mux
        .pad_template("sink_%u")
        .ok_or("efpmux has no sink_%u pad template")?;
    let mux_sink = mux
        .request_pad(&pad_template, None, None)
        .ok_or("failed to request pad from efpmux")?;

    identity_src_pad
        .link(&parser_sink)
        .map_err(|e| format!("link identity -> parser: {:?}", e))?;
    parser_src
        .link(&mux_sink)
        .map_err(|e| format!("link parser -> mux: {:?}", e))?;

    info!(
        "EFPSRT {}: Audio chain linked (track {}): identity -> opusparse -> efpmux ({})",
        instance_id,
        track_index,
        mux_sink.name()
    );

    Ok(())
}

/// Build audio chain for other encoded formats: link directly to efpmux (private data)
fn build_direct_audio_chain(
    mux: &gst::Element,
    identity_src_pad: &gst::Pad,
    instance_id: &str,
    track_index: usize,
) -> Result<(), String> {
    let pad_template = mux
        .pad_template("sink_%u")
        .ok_or("efpmux has no sink_%u pad template")?;
    let mux_sink = mux
        .request_pad(&pad_template, None, None)
        .ok_or("failed to request pad from efpmux")?;

    identity_src_pad
        .link(&mux_sink)
        .map_err(|e| format!("link identity -> mux: {:?}", e))?;

    info!(
        "EFPSRT {}: Audio chain linked (track {}): identity -> efpmux ({}) (private data)",
        instance_id,
        track_index,
        mux_sink.name()
    );

    Ok(())
}

/// Get metadata for EFP/SRT output blocks (for UI/API).
pub fn get_blocks() -> Vec<BlockDefinition> {
    vec![efpsrt_output_definition()]
}

/// Get EFP/SRT Output block definition (metadata only).
fn efpsrt_output_definition() -> BlockDefinition {
    BlockDefinition {
        id: BLOCK_DEFINITION_ID.to_string(),
        name: BLOCK_NAME.to_string(),
        description: "Muxes multiple audio/video streams using EFP (Elastic Frame Protocol) and outputs via SRT. Supports H.264, H.265 video and Opus audio natively. Auto-encodes raw audio to Opus. Other formats are transported as private data.".to_string(),
        category: "Outputs".to_string(),
        exposed_properties: vec![
            ExposedProperty {
                name: "num_video_tracks".to_string(),
                label: "Number of Video Tracks".to_string(),
                description: "Number of video input tracks".to_string(),
                property_type: PropertyType::UInt,
                default_value: Some(PropertyValue::UInt(1)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "num_video_tracks".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "num_audio_tracks".to_string(),
                label: "Number of Audio Tracks".to_string(),
                description: "Number of audio input tracks".to_string(),
                property_type: PropertyType::UInt,
                default_value: Some(PropertyValue::UInt(1)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "num_audio_tracks".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "num_data_tracks".to_string(),
                label: "Number of Data Tracks".to_string(),
                description: "Number of EFP embedded-data input tracks (default: 0). Each track maps to an efpmux 'embed_%u' pad. The connected source must send 'application/x-efp-embedded' caps carrying both 'data-type' and 'stream-id'; caps missing either are rejected. Data rides out on the next frame of the media stream with the matching stream-id, and data addressed to a stream that carries no media is dropped. Media stream-ids are allocated from 1 in pad order, so the video track is 1 and audio tracks follow.".to_string(),
                property_type: PropertyType::UInt,
                default_value: Some(PropertyValue::UInt(0)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "num_data_tracks".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "srt_uri".to_string(),
                label: "SRT URI".to_string(),
                description: "SRT URI, e.g. 'srt://127.0.0.1:5000?mode=caller', 'srt://:5000?mode=listener', or 'srt+relay://<id>' to send via the SRT relay".to_string(),
                property_type: PropertyType::String,
                default_value: Some(PropertyValue::String(DEFAULT_SRT_OUTPUT_URI.to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "srt_uri".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "latency".to_string(),
                label: "SRT Latency (ms)".to_string(),
                description: "SRT latency in milliseconds (default: 125ms)".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(DEFAULT_SRT_LATENCY_MS as i64)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "latency".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "wait_for_connection".to_string(),
                label: "Wait For Connection".to_string(),
                description: "Listener mode: block the stream until a peer connects (default: false). A caller always waits.".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(DEFAULT_SRT_WAIT_FOR_CONNECTION)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "wait_for_connection".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "auto_reconnect".to_string(),
                label: "Auto Reconnect".to_string(),
                description: "Automatically reconnect when connection fails (default: true). Same default across all SRT input/output blocks.".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(DEFAULT_SRT_AUTO_RECONNECT)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "auto_reconnect".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "sync".to_string(),
                label: "Sync".to_string(),
                description: "Synchronize output to pipeline clock (default: false). Enable for playout scenarios where timing matters.".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(false)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "sync".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "mtu".to_string(),
                label: "MTU".to_string(),
                description: "Maximum Transmission Unit for EFP fragments in bytes (default: 1400)".to_string(),
                property_type: PropertyType::UInt,
                default_value: Some(PropertyValue::UInt(DEFAULT_EFP_MTU as u64)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "mtu".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
        ],
        external_pads: ExternalPads {
            inputs: vec![
                ExternalPad {
                    label: Some("V0".to_string()),
                    name: "video_in".to_string(),
                    media_type: MediaType::Video,
                    internal_element_id: "video_input".to_string(),
                    internal_pad_name: "sink".to_string(),
                },
                ExternalPad {
                    label: Some("A0".to_string()),
                    name: "audio_in_0".to_string(),
                    media_type: MediaType::Audio,
                    internal_element_id: "audio_input_0".to_string(),
                    internal_pad_name: "sink".to_string(),
                },
            ],
            outputs: vec![],
        },
        built_in: true,
        ui_metadata: Some(BlockUIMetadata {
            icon: Some("📡".to_string()),
            width: Some(2.5),
            height: Some(3.0),
            ..Default::default()
        }),
    }
}
