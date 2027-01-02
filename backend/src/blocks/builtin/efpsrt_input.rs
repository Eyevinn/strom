//! EFP over SRT input block builder.
//!
//! This block receives an SRT stream carrying EFP (Elastic Frame Protocol) and demuxes
//! it into separate video and audio output pads, plus optional embedded-data
//! outputs carrying efpdemux's `embedded_%u` pads (default: 0 data tracks).
//!
//! Pipeline structure (decode=true, default):
//! ```text
//! srtsrc -> efpdemux -> h264parse -> H.264 decoder -> video_output (identity)
//!                    -> opusdec -> audioconvert -> audioresample -> audio_output_0 (identity)
//! ```
//!
//! Pipeline structure (decode=false, passthrough):
//! ```text
//! srtsrc -> efpdemux -> h264parse -> video_output (identity) -> [external video_out]
//!                    -> audio_output_0 (identity) -> [external audio_out_0]
//! ```
//!
//! Decode mode uses explicit decoder elements (not decodebin) to avoid the
//! chain-completeness / no-more-pads issues that prevent decodebin from
//! exposing its output pads with live EFP streams.
//!
//! No videoconvert is inserted in the decoded video path to preserve GPU memory
//! (e.g. CUDAMemory from nvh264dec) for downstream elements.

use crate::blocks::builtin::efpsrt::track_count;
use crate::blocks::{BlockBuildContext, BlockBuildError, BlockBuildResult, BlockBuilder};
use crate::events::EventBroadcaster;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use strom_types::srt_relay::redact_srt_uri;
use strom_types::{block::*, element::ElementPadRef, FlowId, PropertyValue, *};
use tracing::{debug, error, warn};

/// Block definition id; also selects the block's role on the SRT relay.
const BLOCK_DEFINITION_ID: &str = "builtin.efpsrt_input";

/// Caps name of `efpdemux`'s embedded-data src pad.
const EFP_EMBEDDED_CAPS_NAME: &str = "application/x-efp-embedded";

/// Parse the `data_stream_ids` property into one entry per data track.
///
/// `None` means "whichever embedded pad arrives next", which is how every data
/// track behaved before this property existed and is still the default. A
/// stream ID pins a track to one sender stream, so `data_out_0` means the same
/// thing on every run.
///
/// An empty value gives every track `None`. Otherwise the list must name one
/// stream per track, so a short list cannot silently leave later tracks
/// unpinned when the operator meant to pin them all.
fn parse_data_stream_ids(
    value: Option<&str>,
    num_data_tracks: usize,
) -> Result<Vec<Option<u8>>, BlockBuildError> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(vec![None; num_data_tracks]);
    };

    let mut ids = Vec::new();
    for field in value.split(',') {
        let field = field.trim();
        let id = field.parse::<u8>().map_err(|_| {
            BlockBuildError::InvalidProperty(format!(
                "data_stream_ids: '{}' is not an EFP stream ID (0-255)",
                field
            ))
        })?;
        if id == 0 {
            return Err(BlockBuildError::InvalidProperty(
                "data_stream_ids: stream 0 is reserved and never carries media".to_string(),
            ));
        }
        if ids.contains(&Some(id)) {
            return Err(BlockBuildError::InvalidProperty(format!(
                "data_stream_ids: stream {} is listed twice; one pad cannot feed two outputs",
                id
            )));
        }
        ids.push(Some(id));
    }

    if ids.len() != num_data_tracks {
        return Err(BlockBuildError::InvalidProperty(format!(
            "data_stream_ids lists {} stream(s) but num_data_tracks is {}; \
             list one stream per track, or leave it empty to fill them in arrival order",
            ids.len(),
            num_data_tracks
        )));
    }

    Ok(ids)
}

/// EFP/SRT Input block builder.
pub struct EfpSrtInputBuilder;

impl BlockBuilder for EfpSrtInputBuilder {
    /// With `normalize_segment=never` the operator asked to keep the sender's
    /// absolute PTS, which only means something on a wall-clock pipeline clock.
    fn uses_absolute_timestamps(&self, properties: &HashMap<String, PropertyValue>) -> bool {
        matches!(
            properties.get("normalize_segment"),
            Some(PropertyValue::String(s)) if s == "never"
        )
    }

    fn get_external_pads(
        &self,
        properties: &HashMap<String, PropertyValue>,
    ) -> Option<ExternalPads> {
        let num_video_tracks = track_count(properties, "num_video_tracks").unwrap_or(1);

        let num_audio_tracks = track_count(properties, "num_audio_tracks").unwrap_or(1);

        let num_data_tracks = track_count(properties, "num_data_tracks").unwrap_or(0);

        let mut outputs = Vec::new();

        for i in 0..num_video_tracks {
            outputs.push(ExternalPad {
                label: Some(format!("V{}", i)),
                name: if num_video_tracks == 1 {
                    "video_out".to_string()
                } else {
                    format!("video_out_{}", i)
                },
                media_type: MediaType::Video,
                internal_element_id: if num_video_tracks == 1 {
                    "video_output".to_string()
                } else {
                    format!("video_output_{}", i)
                },
                internal_pad_name: "src".to_string(),
            });
        }

        for i in 0..num_audio_tracks {
            outputs.push(ExternalPad {
                label: Some(format!("A{}", i)),
                name: format!("audio_out_{}", i),
                media_type: MediaType::Audio,
                internal_element_id: format!("audio_output_{}", i),
                internal_pad_name: "src".to_string(),
            });
        }

        for i in 0..num_data_tracks {
            outputs.push(ExternalPad {
                label: Some(format!("D{}", i)),
                name: format!("data_out_{}", i),
                media_type: MediaType::Generic,
                internal_element_id: format!("data_output_{}", i),
                internal_pad_name: "src".to_string(),
            });
        }

        Some(ExternalPads {
            inputs: vec![],
            outputs,
        })
    }

    fn build(
        &self,
        instance_id: &str,
        properties: &HashMap<String, PropertyValue>,
        ctx: &BlockBuildContext,
    ) -> Result<BlockBuildResult, BlockBuildError> {
        let decode = properties
            .get("decode")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(true);

        debug!(
            "Building EFP/SRT Input block instance: {} (decode={})",
            instance_id, decode
        );

        let srt_uri = properties
            .get("srt_uri")
            .and_then(|v| match v {
                PropertyValue::String(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_else(|| DEFAULT_SRT_INPUT_URI.to_string());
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

        let bucket_timeout = properties
            .get("bucket_timeout")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as u32),
                PropertyValue::Int(i) => Some(*i as u32),
                _ => None,
            })
            .unwrap_or(DEFAULT_EFP_BUCKET_TIMEOUT);

        let hol_timeout = properties
            .get("hol_timeout")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as u32),
                PropertyValue::Int(i) => Some(*i as u32),
                _ => None,
            })
            .unwrap_or(DEFAULT_EFP_HOL_TIMEOUT);

        let normalize_segment = properties
            .get("normalize_segment")
            .and_then(|v| match v {
                PropertyValue::String(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_else(|| "auto".to_string());
        if !matches!(normalize_segment.as_str(), "auto" | "always" | "never") {
            return Err(BlockBuildError::InvalidProperty(format!(
                "normalize_segment must be one of 'auto', 'always', 'never' (got '{}')",
                normalize_segment
            )));
        }

        let num_video_tracks = track_count(properties, "num_video_tracks").unwrap_or(1);

        let num_audio_tracks = track_count(properties, "num_audio_tracks").unwrap_or(1);

        let num_data_tracks = track_count(properties, "num_data_tracks").unwrap_or(0);

        // Create srtsrc
        let src_id = format!("{}:srtsrc", instance_id);
        let srtsrc = gst::ElementFactory::make("srtsrc")
            .name(&src_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("srtsrc: {}", e)))?;

        srtsrc.set_property("uri", &srt_uri);
        srtsrc.set_property("latency", latency);

        let keep_listening = properties
            .get("keep_listening")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(DEFAULT_SRT_KEEP_LISTENING);

        if srtsrc.has_property("keep-listening") {
            srtsrc.set_property("keep-listening", keep_listening);
        }

        let auto_reconnect = properties
            .get("auto_reconnect")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(DEFAULT_SRT_AUTO_RECONNECT);

        if srtsrc.has_property("auto-reconnect") {
            srtsrc.set_property("auto-reconnect", auto_reconnect);
        }

        let wait_for_connection = properties
            .get("wait_for_connection")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(DEFAULT_SRT_WAIT_FOR_CONNECTION);

        if srtsrc.has_property("wait-for-connection") {
            srtsrc.set_property("wait-for-connection", wait_for_connection);
        }

        debug!(
            "SRT source configured: uri={}, latency={}ms, keep-listening={}, auto-reconnect={}, wait-for-connection={}",
            redact_srt_uri(&srt_uri), latency, keep_listening, auto_reconnect, wait_for_connection
        );

        // Always use efpdemux directly. In decode mode, explicit decoder elements
        // are created dynamically in the pad-added handler.
        let demux_id = format!("{}:efpdemux", instance_id);
        let demux_element = gst::ElementFactory::make("efpdemux")
            .name(&demux_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("efpdemux: {}", e)))?;
        demux_element.set_property("bucket-timeout", bucket_timeout);
        demux_element.set_property("hol-timeout", hol_timeout);
        if demux_element.has_property("normalize-segment") {
            demux_element.set_property_from_str("normalize-segment", &normalize_segment);
        } else {
            warn!(
                "EFP demuxer does not expose 'normalize-segment' (requires gst-plugin-efp >= 0.2.6); \
                 ignoring normalize_segment={}",
                normalize_segment
            );
        }

        debug!(
            "EFP demuxer configured: bucket-timeout={}, hol-timeout={}, normalize-segment={}",
            bucket_timeout, hol_timeout, normalize_segment
        );

        let mut elements = vec![
            (src_id.clone(), srtsrc),
            (demux_id.clone(), demux_element.clone()),
        ];

        // Create video output identity elements
        let mut video_guards = Vec::new();
        for i in 0..num_video_tracks {
            let element_id = if num_video_tracks == 1 {
                format!("{}:video_output", instance_id)
            } else {
                format!("{}:video_output_{}", instance_id, i)
            };
            let identity = gst::ElementFactory::make("identity")
                .name(&element_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("video identity {}: {}", i, e))
                })?;
            let guard = Arc::new(AtomicBool::new(false));
            video_guards.push((identity.downgrade(), guard));
            elements.push((element_id, identity));
        }

        // Create audio output identity elements
        let mut audio_guards = Vec::new();
        for i in 0..num_audio_tracks {
            let element_id = format!("{}:audio_output_{}", instance_id, i);
            let identity = gst::ElementFactory::make("identity")
                .name(&element_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("audio identity {}: {}", i, e))
                })?;
            let guard = Arc::new(AtomicBool::new(false));
            audio_guards.push((identity.downgrade(), guard));
            elements.push((element_id, identity));
        }

        // Create embedded-data output identity elements, one per data track.
        // efpdemux publishes one `embedded_<stream-id>` pad per EFP stream that
        // carries data. A track with a configured stream ID takes that stream's
        // pad; the rest are filled in arrival order, the way audio outputs are.
        let data_stream_ids = parse_data_stream_ids(
            properties.get("data_stream_ids").and_then(|v| match v {
                PropertyValue::String(s) => Some(s.as_str()),
                _ => None,
            }),
            num_data_tracks,
        )?;

        let mut data_guards = Vec::new();
        for (i, stream_id) in data_stream_ids.iter().enumerate() {
            let element_id = format!("{}:data_output_{}", instance_id, i);
            let identity = gst::ElementFactory::make("identity")
                .name(&element_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("data identity {}: {}", i, e))
                })?;
            let guard = Arc::new(AtomicBool::new(false));
            data_guards.push((identity.downgrade(), guard, *stream_id));
            elements.push((element_id, identity));
        }

        // Setup dynamic pad linking on efpdemux pad-added.
        // - decode mode: video via h264parse + decoder, audio via opusdec + audioconvert + audioresample.
        // - passthrough mode: video via h264parse, audio linked directly.
        let instance_id_clone = instance_id.to_string();
        let mode_label = if decode { "decode" } else { "passthrough" };
        let mode_label_owned = mode_label.to_string();

        demux_element.connect_pad_added(move |element, pad| {
            let caps = pad.current_caps().or_else(|| {
                let query_caps = pad.query_caps(None);
                if !query_caps.is_any() && !query_caps.is_empty() {
                    Some(query_caps)
                } else {
                    None
                }
            });

            let caps_name = caps
                .as_ref()
                .and_then(|c| c.structure(0))
                .map(|s| s.name().to_string());

            let pad_name = pad.name().to_string();

            let is_video = caps_name
                .as_ref()
                .map(|n| n.starts_with("video/"))
                .unwrap_or(false);
            let is_audio = caps_name
                .as_ref()
                .map(|n| n.starts_with("audio/"))
                .unwrap_or(false);
            let is_data = caps_name
                .as_deref()
                .map(|n| n == EFP_EMBEDDED_CAPS_NAME)
                .unwrap_or(false);

            debug!(
                "EFPSRT Input {} ({}): pad added: {} (caps: {})",
                instance_id_clone,
                mode_label_owned,
                pad_name,
                caps_name.as_deref().unwrap_or("unknown")
            );

            if is_video {
                for (weak_identity, guard) in &video_guards {
                    if guard.swap(true, Ordering::SeqCst) {
                        continue;
                    }

                    if let Some(identity) = weak_identity.upgrade() {
                        if decode {
                            // Decode mode: h264parse -> H.264 decoder -> identity
                            // No videoconvert to preserve GPU memory from hardware decoders.
                            if let Err(e) =
                                link_decoded_video(element, pad, &identity, &instance_id_clone)
                            {
                                error!(
                                    "EFPSRT Input {}: Failed to link decoded video pad {}: {}",
                                    instance_id_clone, pad_name, e
                                );
                                guard.store(false, Ordering::SeqCst);
                                continue;
                            }
                        } else {
                            // Passthrough mode: insert h264parse
                            if let Err(e) =
                                link_passthrough_video(element, pad, &identity, &instance_id_clone)
                            {
                                error!(
                                    "EFPSRT Input {}: Failed to link passthrough video pad {}: {}",
                                    instance_id_clone, pad_name, e
                                );
                                guard.store(false, Ordering::SeqCst);
                                continue;
                            }
                        }
                        debug!(
                            "EFPSRT Input {}: Linked video pad {} -> {}",
                            instance_id_clone,
                            pad_name,
                            identity.name()
                        );
                        return;
                    }
                }
                warn!(
                    "EFPSRT Input {}: No available video output for pad {}",
                    instance_id_clone, pad_name
                );
            } else if is_audio {
                for (weak_identity, guard) in &audio_guards {
                    if guard.swap(true, Ordering::SeqCst) {
                        continue;
                    }

                    if let Some(identity) = weak_identity.upgrade() {
                        if decode {
                            // Decode mode: opusdec -> audioconvert -> audioresample -> identity
                            if let Err(e) =
                                link_decoded_audio(element, pad, &identity, &instance_id_clone)
                            {
                                error!(
                                    "EFPSRT Input {}: Failed to link decoded audio pad {}: {}",
                                    instance_id_clone, pad_name, e
                                );
                                guard.store(false, Ordering::SeqCst);
                                continue;
                            }
                        } else {
                            // Passthrough mode: link directly
                            if let Some(sink_pad) = identity.static_pad("sink") {
                                if let Err(e) = pad.link(&sink_pad) {
                                    error!(
                                        "EFPSRT Input {}: Failed to link audio pad {}: {:?}",
                                        instance_id_clone, pad_name, e
                                    );
                                    guard.store(false, Ordering::SeqCst);
                                    continue;
                                }
                            }
                        }
                        debug!(
                            "EFPSRT Input {}: Linked audio pad {} -> {}",
                            instance_id_clone,
                            pad_name,
                            identity.name()
                        );
                        return;
                    }
                }
                warn!(
                    "EFPSRT Input {}: No available audio output for pad {}",
                    instance_id_clone, pad_name
                );
            } else if is_data {
                // Embedded data is opaque bytes — nothing to parse or decode in
                // either mode, so it is always linked straight through.
                //
                // gst-plugin-efp v0.4.0 puts the sender's stream ID on these
                // caps. A track configured for that stream takes the pad;
                // otherwise the first unconfigured track does, so a flow that
                // never set data_stream_ids behaves as it did before.
                let pad_stream_id = caps
                    .as_ref()
                    .and_then(|c| c.structure(0))
                    .and_then(|s| s.get::<i32>("stream-id").ok())
                    .and_then(|id| u8::try_from(id).ok());

                let matches_pad = |configured: Option<u8>| match (configured, pad_stream_id) {
                    (Some(want), Some(got)) => want == got,
                    (Some(_), None) => false,
                    (None, _) => true,
                };

                // Pinned tracks first, so an unpinned track cannot swallow a pad
                // another track was configured to receive.
                let ordered = data_guards
                    .iter()
                    .filter(|(_, _, configured)| configured.is_some())
                    .chain(
                        data_guards
                            .iter()
                            .filter(|(_, _, configured)| configured.is_none()),
                    );

                for (weak_identity, guard, configured) in ordered {
                    if !matches_pad(*configured) {
                        continue;
                    }
                    if guard.swap(true, Ordering::SeqCst) {
                        continue;
                    }

                    if let Some(identity) = weak_identity.upgrade() {
                        let sink_pad = match identity.static_pad("sink") {
                            Some(p) => p,
                            None => {
                                guard.store(false, Ordering::SeqCst);
                                continue;
                            }
                        };
                        if let Err(e) = pad.link(&sink_pad) {
                            error!(
                                "EFPSRT Input {}: Failed to link embedded-data pad {}: {:?}",
                                instance_id_clone, pad_name, e
                            );
                            guard.store(false, Ordering::SeqCst);
                            continue;
                        }
                        debug!(
                            "EFPSRT Input {}: Linked embedded-data pad {} -> {}",
                            instance_id_clone,
                            pad_name,
                            identity.name()
                        );
                        return;
                    }
                }
                warn!(
                    "EFPSRT Input {}: No available data output for pad {}",
                    instance_id_clone, pad_name
                );
            } else {
                debug!(
                    "EFPSRT Input {}: Ignoring pad {} with caps {}",
                    instance_id_clone,
                    pad_name,
                    caps_name.as_deref().unwrap_or("unknown")
                );
            }
        });

        // Internal link: srtsrc -> efpdemux
        let internal_links = vec![(
            ElementPadRef::pad(&src_id, "src"),
            ElementPadRef::pad(&demux_id, "sink"),
        )];

        debug!(
            "Created EFP/SRT Input block ({}) with {} video output(s) and {} audio output(s)",
            mode_label, num_video_tracks, num_audio_tracks
        );

        // If the operator asked for `never`, absolute PTS must survive as running-time.
        // That only works when the pipeline clock is globally meaningful (realtime/TAI
        // or a network clock). Monotonic pipeline clock + normalize=never = nonsense
        // timestamps — warn the operator at pipeline-start.
        let bus_message_handler = if normalize_segment == "never" {
            let instance_id_for_handler = instance_id.to_string();
            let demux_weak = demux_element.downgrade();
            Some(Box::new(
                move |bus: &gst::Bus, _flow_id: FlowId, _events: EventBroadcaster| {
                    connect_clock_check_handler(bus, instance_id_for_handler, demux_weak)
                },
            ) as crate::blocks::BusMessageConnectFn)
        } else {
            None
        };

        Ok(BlockBuildResult {
            elements,
            internal_links,
            bus_message_handler,
            pad_properties: HashMap::new(),
        })
    }
}

/// Dynamically insert h264parse + video decoder between an efpdemux video pad and identity.
/// efpdemux pad -> h264parse -> H.264 decoder -> deinterlace -> identity
///
/// The decoder is picked once `h264parse` knows the stream (profile, chroma
/// format, bit depth): the host's highest-ranked decoder that takes those
/// caps, by rank. A 4:2:2 or 10-bit stream thereby skips a hardware decoder
/// that cannot take it instead of failing to negotiate.
fn link_decoded_video(
    element: &gst::Element,
    src_pad: &gst::Pad,
    identity: &gst::Element,
    instance_id: &str,
) -> Result<(), String> {
    let bin = element
        .parent()
        .and_then(|p| p.downcast::<gst::Bin>().ok())
        .ok_or("parent is not a Bin")?;

    let parser_name = format!("{}:video_parser_{}", instance_id, src_pad.name());
    let parser = gst::ElementFactory::make("h264parse")
        .name(&parser_name)
        .property("config-interval", 1i32)
        .build()
        .map_err(|e| format!("h264parse: {}", e))?;

    bin.add(&parser)
        .map_err(|e| format!("add h264parse: {}", e))?;
    parser
        .sync_state_with_parent()
        .map_err(|e| format!("sync h264parse: {}", e))?;

    // One-shot CAPS probe on the parser's output: fires per event, never per
    // buffer, and captures only weak references and owned strings. It runs
    // before the event goes to a peer, so the decoder linked here gets the
    // CAPS event itself, and the sticky events before it.
    let parser_src = parser.static_pad("src").ok_or("h264parse has no src pad")?;
    let weak_bin = bin.downgrade();
    let weak_identity = identity.downgrade();
    let decoder_name = format!("{}:video_decoder_{}", instance_id, src_pad.name());
    let label = src_pad.name().to_string();
    let instance = instance_id.to_string();
    parser_src.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |pad, info| {
        let Some(gst::PadProbeData::Event(event)) = &info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let gst::EventView::Caps(caps_event) = event.view() else {
            return gst::PadProbeReturn::Ok;
        };
        let (Some(bin), Some(identity)) = (weak_bin.upgrade(), weak_identity.upgrade()) else {
            return gst::PadProbeReturn::Remove;
        };
        if let Err(e) = link_decoder(
            &bin,
            pad,
            caps_event.caps_owned(),
            &identity,
            &decoder_name,
            &instance,
            &label,
        ) {
            error!("EFPSRT Input {}: {}", instance, e);
            // Name the reason in the flow's error, not only a later not-linked.
            if let Some(parser) = pad.parent_element() {
                gst::element_error!(
                    parser,
                    gst::StreamError::CodecNotFound,
                    ("EFPSRT Input {}: {}", instance, e)
                );
            }
        }
        gst::PadProbeReturn::Remove
    });

    // Link source pad last
    let parser_sink = parser
        .static_pad("sink")
        .ok_or("h264parse has no sink pad")?;
    src_pad
        .link(&parser_sink)
        .map_err(|e| format!("link efpdemux -> h264parse: {:?}", e))?;

    debug!(
        "EFPSRT Input {}: Linked {} -> h264parse; the decoder follows the stream's caps",
        instance_id,
        src_pad.name(),
    );
    Ok(())
}

/// Build the best decoder for `caps` and link `parser_src` -> decoder ->
/// deinterlace -> `identity`. Tries the candidates by rank and takes the
/// first that opens: a hardware decoder whose CUDA context or VA display
/// cannot be opened fails on the way to READY, and the next candidate is
/// tried (see `start_decoder`).
fn link_decoder(
    bin: &gst::Bin,
    parser_src: &gst::Pad,
    caps: gst::Caps,
    identity: &gst::Element,
    decoder_name: &str,
    instance_id: &str,
    pad_label: &str,
) -> Result<(), String> {
    let decoder = crate::gst::software_decoder::decoders_for(&caps)
        .into_iter()
        .find_map(|factory| start_decoder(bin, &factory, decoder_name))
        .ok_or_else(|| format!("no usable H.264 decoder takes {}", caps))?;

    // decoder -> deinterlace -> identity. Interlaced broadcast feeds (e.g.
    // 1080i50) must be deinterlaced before the GL vision mixer; the helper's
    // caps probe forces deinterlacing only when the source is interlaced/mixed.
    let decoder_src = decoder.static_pad("src").ok_or("decoder has no src pad")?;
    super::decode_chain::link_raw_video_through_deinterlace(
        bin,
        &decoder_src,
        identity,
        instance_id,
        pad_label,
    )?;
    let decoder_sink = decoder
        .static_pad("sink")
        .ok_or("decoder has no sink pad")?;
    parser_src
        .link(&decoder_sink)
        .map_err(|e| format!("link h264parse -> decoder: {:?}", e))?;

    debug!(
        "EFPSRT Input {}: {} decodes with {}",
        instance_id,
        pad_label,
        decoder
            .factory()
            .map(|f| f.name().to_string())
            .unwrap_or_default(),
    );
    Ok(())
}

/// Make a decoder with `factory`, open it and add it to `bin` in the bin's
/// state; `None` when it cannot be built or opened.
///
/// The decoder is taken to READY (where a hardware decoder opens its CUDA
/// context or VA display) before it is added: without a parent its error
/// message goes nowhere, while in the bin it would reach the pipeline bus and
/// fail the whole flow although the next candidate works. The top-level
/// bin's contexts are set on it first, so it shares the pipeline's GPU
/// contexts as it would when added.
fn start_decoder(
    bin: &gst::Bin,
    factory: &gst::ElementFactory,
    name: &str,
) -> Option<gst::Element> {
    let decoder = match factory.create().name(name).build() {
        Ok(decoder) => decoder,
        Err(e) => {
            debug!("{}: {} unusable: {}", name, factory.name(), e);
            return None;
        }
    };
    let mut top: gst::Element = bin.clone().upcast();
    while let Some(parent) = top.parent().and_then(|p| p.downcast::<gst::Element>().ok()) {
        top = parent;
    }
    for context in top.contexts() {
        decoder.set_context(&context);
    }
    if let Err(e) = decoder.set_state(gst::State::Ready) {
        debug!("{}: {} does not open: {}", name, factory.name(), e);
        let _ = decoder.set_state(gst::State::Null);
        return None;
    }
    if bin.add(&decoder).is_err() {
        let _ = decoder.set_state(gst::State::Null);
        return None;
    }
    if let Err(e) = decoder.sync_state_with_parent() {
        debug!("{}: {} does not start: {}", name, factory.name(), e);
        let _ = decoder.set_state(gst::State::Null);
        let _ = bin.remove(&decoder);
        return None;
    }
    Some(decoder)
}

/// Dynamically insert opusdec + audioconvert + audioresample between an efpdemux audio pad and identity.
/// efpdemux pad -> opusdec -> audioconvert -> audioresample -> identity
fn link_decoded_audio(
    element: &gst::Element,
    src_pad: &gst::Pad,
    identity: &gst::Element,
    instance_id: &str,
) -> Result<(), String> {
    let bin = element
        .parent()
        .and_then(|p| p.downcast::<gst::Bin>().ok())
        .ok_or("parent is not a Bin")?;

    let dec_name = format!("{}:opusdec_{}", instance_id, src_pad.name());
    let convert_name = format!("{}:audioconvert_{}", instance_id, src_pad.name());
    let resample_name = format!("{}:audioresample_{}", instance_id, src_pad.name());

    let opusdec = gst::ElementFactory::make("opusdec")
        .name(&dec_name)
        .build()
        .map_err(|e| format!("opusdec: {}", e))?;
    let audioconvert = gst::ElementFactory::make("audioconvert")
        .name(&convert_name)
        .build()
        .map_err(|e| format!("audioconvert: {}", e))?;
    let audioresample = gst::ElementFactory::make("audioresample")
        .name(&resample_name)
        .build()
        .map_err(|e| format!("audioresample: {}", e))?;

    bin.add_many([&opusdec, &audioconvert, &audioresample])
        .map_err(|e| format!("add audio decode chain: {}", e))?;

    // Link downstream: opusdec -> audioconvert -> audioresample -> identity
    opusdec
        .link(&audioconvert)
        .map_err(|e| format!("link opusdec -> audioconvert: {}", e))?;
    audioconvert
        .link(&audioresample)
        .map_err(|e| format!("link audioconvert -> audioresample: {}", e))?;
    let resample_src = audioresample
        .static_pad("src")
        .ok_or("audioresample has no src pad")?;
    let identity_sink = identity
        .static_pad("sink")
        .ok_or("identity has no sink pad")?;
    resample_src
        .link(&identity_sink)
        .map_err(|e| format!("link audioresample -> identity: {:?}", e))?;

    opusdec
        .sync_state_with_parent()
        .map_err(|e| format!("sync opusdec: {}", e))?;
    audioconvert
        .sync_state_with_parent()
        .map_err(|e| format!("sync audioconvert: {}", e))?;
    audioresample
        .sync_state_with_parent()
        .map_err(|e| format!("sync audioresample: {}", e))?;

    // Link source pad last
    let dec_sink = opusdec
        .static_pad("sink")
        .ok_or("opusdec has no sink pad")?;
    src_pad
        .link(&dec_sink)
        .map_err(|e| format!("link efpdemux -> opusdec: {:?}", e))?;

    debug!(
        "EFPSRT Input {}: Linked audio decode chain: {} -> opusdec -> audioconvert -> audioresample -> {}",
        instance_id,
        src_pad.name(),
        identity.name()
    );
    Ok(())
}

/// Dynamically insert h264parse between an efpdemux video pad and an identity element (passthrough mode).
/// efpdemux pad -> h264parse (config-interval=1) -> identity
fn link_passthrough_video(
    element: &gst::Element,
    src_pad: &gst::Pad,
    identity: &gst::Element,
    instance_id: &str,
) -> Result<(), String> {
    let bin = element
        .parent()
        .and_then(|p| p.downcast::<gst::Bin>().ok())
        .ok_or("parent is not a Bin")?;

    let parser_name = format!("{}:video_parser_{}", instance_id, src_pad.name());
    let parser = gst::ElementFactory::make("h264parse")
        .name(&parser_name)
        .property("config-interval", 1i32)
        .build()
        .map_err(|e| format!("h264parse: {}", e))?;

    bin.add(&parser)
        .map_err(|e| format!("add h264parse: {}", e))?;

    // Link downstream first: h264parse -> identity
    let parser_src = parser.static_pad("src").ok_or("h264parse has no src pad")?;
    let identity_sink = identity
        .static_pad("sink")
        .ok_or("identity has no sink pad")?;
    parser_src
        .link(&identity_sink)
        .map_err(|e| format!("link h264parse -> identity: {:?}", e))?;

    parser
        .sync_state_with_parent()
        .map_err(|e| format!("sync h264parse: {}", e))?;

    // Link source pad last to start data flow when chain is ready
    let parser_sink = parser
        .static_pad("sink")
        .ok_or("h264parse has no sink pad")?;
    src_pad
        .link(&parser_sink)
        .map_err(|e| format!("link efpdemux -> h264parse: {:?}", e))?;

    debug!(
        "EFPSRT Input {}: Inserted h264parse (config-interval=1) for pad {}",
        instance_id,
        src_pad.name()
    );
    Ok(())
}

/// Connect a handler that inspects the pipeline clock once the pipeline enters
/// Playing, and warns if the operator chose `normalize_segment=never` while
/// running on a monotonic clock. That combination produces running-times
/// anchored to a sender-local wallclock with a receiver-local monotonic base
/// — i.e. nonsense — and is almost always a configuration error.
fn connect_clock_check_handler(
    bus: &gst::Bus,
    instance_id: String,
    demux: gst::glib::WeakRef<gst::Element>,
) -> gst::glib::SignalHandlerId {
    use gst::MessageView;
    let already_checked = Arc::new(AtomicBool::new(false));
    bus.connect_message(Some("state-changed"), move |_bus, msg| {
        if already_checked.load(Ordering::SeqCst) {
            return;
        }
        let state_changed = match msg.view() {
            MessageView::StateChanged(sc) => sc,
            _ => return,
        };
        if state_changed.current() != gst::State::Playing {
            return;
        }
        // Only care about the pipeline's state change, not individual elements.
        let src = match msg.src() {
            Some(s) => s,
            None => return,
        };
        if src.downcast_ref::<gst::Pipeline>().is_none() {
            return;
        }
        let Some(demux) = demux.upgrade() else {
            return;
        };
        let Some(clock) = demux.clock() else {
            return;
        };
        let type_name = clock.type_().name();
        let is_monotonic = match type_name {
            "GstPtpClock" | "GstNtpClock" | "GstNetClientClock" => false,
            "GstSystemClock" => matches!(
                clock.property::<gst::ClockType>("clock-type"),
                gst::ClockType::Monotonic
            ),
            _ => false,
        };
        already_checked.store(true, Ordering::SeqCst);
        if is_monotonic {
            warn!(
                "EFPSRT Input {}: normalize_segment=never but pipeline clock is monotonic ({}). \
                 Absolute PTS won't map to a meaningful running-time. Configure the pipeline \
                 with a realtime/TAI/NTP/PTP clock. normalize_segment=auto is not an \
                 alternative: under a monotonic clock it normalizes, which drops absolute PTS.",
                instance_id, type_name
            );
        } else {
            debug!(
                "EFPSRT Input {}: normalize_segment=never running on clock '{}' — OK",
                instance_id, type_name
            );
        }
    })
}

/// Get metadata for EFP/SRT input blocks (for UI/API).
pub fn get_blocks() -> Vec<BlockDefinition> {
    vec![efpsrt_input_definition()]
}

/// Get EFP/SRT Input block definition (metadata only).
fn efpsrt_input_definition() -> BlockDefinition {
    BlockDefinition {
        id: BLOCK_DEFINITION_ID.to_string(),
        name: "EFP/SRT Input".to_string(),
        description: "Receives an SRT stream carrying EFP (Elastic Frame Protocol) and demuxes it into separate video and audio outputs. Supports decode (default) and passthrough modes.".to_string(),
        category: "Inputs".to_string(),
        exposed_properties: vec![
            ExposedProperty {
                name: "num_video_tracks".to_string(),
                label: "Number of Video Tracks".to_string(),
                description: "Number of video output tracks".to_string(),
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
                description: "Number of audio output tracks".to_string(),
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
                description: "Number of EFP embedded-data output tracks (default: 0). Each track is an output pad carrying one sender stream's embedded data. By default the pads are filled in arrival order; set 'data_stream_ids' to pin each track to a stream instead.".to_string(),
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
                name: "data_stream_ids".to_string(),
                label: "Data Track Stream IDs".to_string(),
                description: "Which EFP stream feeds each data track, as a comma-separated list with one entry per track (e.g. '2,1'). Empty (default) fills the tracks in arrival order, so which sender stream reaches 'data_out_0' can differ between runs. Stream IDs are assigned by the sender from 1 in pad order, so a sender with one video and one audio track uses 1 for video and 2 for audio. Stream 0 is reserved.".to_string(),
                property_type: PropertyType::String,
                default_value: Some(PropertyValue::String(String::new())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "data_stream_ids".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "srt_uri".to_string(),
                label: "SRT URI".to_string(),
                description: "SRT URI, e.g. 'srt://:4000?mode=listener', 'srt://192.0.2.1:4000?mode=caller', or 'srt+relay://<id>' to receive via the SRT relay".to_string(),
                property_type: PropertyType::String,
                default_value: Some(PropertyValue::String(
                    DEFAULT_SRT_INPUT_URI.to_string(),
                )),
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
                description: "SRT latency in milliseconds".to_string(),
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
                description: "Block the stream until a peer connects (default: false). Same default across all SRT input/output blocks.".to_string(),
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
                name: "keep_listening".to_string(),
                label: "Keep Listening".to_string(),
                description: "Keep SRT source alive after peer disconnect so reconnects don't require a flow restart (default: true). Same default across all SRT input/output blocks (where applicable).".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(DEFAULT_SRT_KEEP_LISTENING)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "keep_listening".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "decode".to_string(),
                label: "Decode".to_string(),
                description: "Decode video/audio streams (true) or pass through encoded elementary streams (false)".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(true)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "decode".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "bucket_timeout".to_string(),
                label: "Bucket Timeout".to_string(),
                description: "EFP bucket timeout in units of 10ms (default: 5 = 50ms)".to_string(),
                property_type: PropertyType::UInt,
                default_value: Some(PropertyValue::UInt(DEFAULT_EFP_BUCKET_TIMEOUT as u64)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "bucket_timeout".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "hol_timeout".to_string(),
                label: "HOL Timeout".to_string(),
                description: "EFP head-of-line timeout in units of 10ms (default: 5 = 50ms)".to_string(),
                property_type: PropertyType::UInt,
                default_value: Some(PropertyValue::UInt(DEFAULT_EFP_HOL_TIMEOUT as u64)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "hol_timeout".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "normalize_segment".to_string(),
                label: "Normalize Segment".to_string(),
                description: "How to set segment.start on outgoing pads. 'auto' (default) \
                    picks based on the pipeline clock: monotonic → normalize, \
                    realtime/TAI/NTP/PTP → pass absolute PTS through. 'always' forces \
                    normalization (legacy). 'never' preserves absolute PTS — required \
                    for cross-source synchronization.".to_string(),
                property_type: PropertyType::Enum {
                    values: vec![
                        EnumValue {
                            value: "auto".to_string(),
                            label: Some("Auto (based on pipeline clock)".to_string()),
                            visible_when: None,
                        },
                        EnumValue {
                            value: "always".to_string(),
                            label: Some("Always normalize".to_string()),
                            visible_when: None,
                        },
                        EnumValue {
                            value: "never".to_string(),
                            label: Some("Never (preserve absolute PTS)".to_string()),
                            visible_when: None,
                        },
                    ],
                },
                default_value: Some(PropertyValue::String("auto".to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "normalize_segment".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
        ],
        external_pads: ExternalPads {
            inputs: vec![],
            outputs: vec![
                ExternalPad {
                    label: Some("V0".to_string()),
                    name: "video_out".to_string(),
                    media_type: MediaType::Video,
                    internal_element_id: "video_output".to_string(),
                    internal_pad_name: "src".to_string(),
                },
                ExternalPad {
                    label: Some("A0".to_string()),
                    name: "audio_out_0".to_string(),
                    media_type: MediaType::Audio,
                    internal_element_id: "audio_output_0".to_string(),
                    internal_pad_name: "src".to_string(),
                },
            ],
        },
        built_in: true,
        ui_metadata: Some(BlockUIMetadata {
            icon: Some("📡".to_string()),
            width: Some(2.5),
            height: Some(2.0),
            ..Default::default()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gstreamer as gst;

    /// Initialise GStreamer and register the EFP plugin. efpdemux is a Rust
    /// plugin linked into Strom, not installed system-wide; main.rs registers
    /// it at startup, so the lib test binary has to do the same.
    fn init_gst() {
        static REGISTER: std::sync::Once = std::sync::Once::new();
        REGISTER.call_once(|| {
            gst::init().expect("GStreamer init");
            gst_plugin_efp::plugin_register_static().expect("register the EFP plugin");
        });
    }

    fn build_with_normalize_segment(value: &str) -> Result<BlockBuildResult, BlockBuildError> {
        let mut properties = HashMap::new();
        properties.insert(
            "normalize_segment".to_string(),
            PropertyValue::String(value.to_string()),
        );
        let ctx = BlockBuildContext::new(vec![], "all".to_string());
        EfpSrtInputBuilder.build("test_instance", &properties, &ctx)
    }

    fn find_demux(result: &BlockBuildResult) -> gst::Element {
        result
            .elements
            .iter()
            .find(|(id, _)| id.ends_with(":efpdemux"))
            .map(|(_, e)| e.clone())
            .expect("block result must contain an efpdemux element")
    }

    /// The demuxer's `normalize-segment` value as its enum nick. The property
    /// is a GEnum, so `get::<i32>()` fails on it; read the nick instead.
    fn demux_mode_nick(demux: &gst::Element) -> String {
        let value = demux.property_value("normalize-segment");
        let (_, enum_value) = gst::glib::EnumValue::from_value(&value)
            .expect("normalize-segment must be an enum property");
        enum_value.nick().to_string()
    }

    /// An empty or blank `data_stream_ids` means "fill the tracks in arrival
    /// order", not a list with one unparsable entry. The build-level guard is
    /// `input_block_builds_with_an_empty_data_stream_ids_list` in the EFP/SRT
    /// round-trip test.
    #[test]
    fn data_stream_ids_empty_or_blank_leaves_every_track_unpinned() {
        for value in [None, Some(""), Some("  ")] {
            assert_eq!(
                parse_data_stream_ids(value, 2).expect("an empty list must parse"),
                vec![None, None],
                "data_stream_ids={:?}",
                value
            );
        }
        assert_eq!(
            parse_data_stream_ids(Some(""), 0).expect("an empty list must parse"),
            Vec::<Option<u8>>::new()
        );
    }

    #[test]
    fn data_stream_ids_pins_one_stream_per_track() {
        assert_eq!(
            parse_data_stream_ids(Some("3"), 1).expect("one stream for one track"),
            vec![Some(3)]
        );
        assert_eq!(
            parse_data_stream_ids(Some(" 5 , 7 "), 2).expect("whitespace around entries"),
            vec![Some(5), Some(7)]
        );
    }

    /// An empty entry inside a list is an error, not skipped. Two tracks, so
    /// skipping it would leave a list of the right length and build.
    #[test]
    fn data_stream_ids_rejects_an_empty_entry() {
        assert!(matches!(
            parse_data_stream_ids(Some("1,,2"), 2),
            Err(BlockBuildError::InvalidProperty(_))
        ));
    }

    #[test]
    fn normalize_segment_is_applied_to_demux() {
        init_gst();
        for mode in ["never", "always", "auto"] {
            let result = build_with_normalize_segment(mode).expect("build should succeed");
            assert_eq!(
                demux_mode_nick(&find_demux(&result)),
                mode,
                "normalize_segment={} must reach the demuxer",
                mode
            );
        }
    }

    #[test]
    fn normalize_segment_auto_is_default() {
        init_gst();
        let ctx = BlockBuildContext::new(vec![], "all".to_string());
        let result = EfpSrtInputBuilder
            .build("test_instance", &HashMap::new(), &ctx)
            .expect("build should succeed with no properties");
        assert_eq!(
            demux_mode_nick(&find_demux(&result)),
            "auto",
            "default normalize_segment must be Auto"
        );
    }

    #[test]
    fn declares_absolute_timestamps_only_for_normalize_segment_never() {
        let with = |value: Option<&str>| {
            let mut properties = HashMap::new();
            if let Some(v) = value {
                properties.insert(
                    "normalize_segment".to_string(),
                    PropertyValue::String(v.to_string()),
                );
            }
            EfpSrtInputBuilder.uses_absolute_timestamps(&properties)
        };
        assert!(with(Some("never")));
        assert!(!with(Some("auto")));
        assert!(!with(Some("always")));
        assert!(!with(None), "the default is auto, which does not declare");
    }

    #[test]
    fn normalize_segment_invalid_value_errors() {
        init_gst();
        let result = build_with_normalize_segment("sometimes");
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("invalid value should produce InvalidProperty, got Ok"),
        };
        match err {
            BlockBuildError::InvalidProperty(msg) => {
                assert!(
                    msg.contains("normalize_segment"),
                    "error should mention the offending property, got: {}",
                    msg
                );
            }
            other => panic!("expected InvalidProperty, got {:?}", other),
        }
    }

    /// Decode `format` H.264 through the block's own decode chain
    /// (`link_decoded_video`) and count the frames that reach its output.
    fn frames_through_decode_chain(format: &str) -> Result<u64, String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;

        gst::init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers=10 ! \
             video/x-raw,format={format},width=320,height=240,framerate=30/1 ! \
             x264enc name=enc tune=zerolatency \
             identity name=out ! fakesink sync=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let encoder = pipeline.by_name("enc").unwrap();
        let identity = pipeline.by_name("out").unwrap();
        let frames = Arc::new(AtomicU64::new(0));
        let counter = frames.clone();
        identity
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        link_decoded_video(
            &encoder,
            &encoder.static_pad("src").unwrap(),
            &identity,
            "efp",
        )?;

        pipeline.set_state(gst::State::Playing).unwrap();
        let msg = pipeline
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(20),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .ok_or("timed out")?;
        pipeline.set_state(gst::State::Null).unwrap();
        if let gst::MessageView::Error(e) = msg.view() {
            return Err(format!("{} ({:?})", e.error(), e.debug()));
        }
        Ok(frames.load(Ordering::Relaxed))
    }

    /// A 4:2:2 10-bit stream (High 4:2:2) is decoded by a decoder that takes
    /// it. NVDEC, VA and D3D advertise only the profiles their hardware has;
    /// picked without the parsed caps, such a decoder fails with
    /// not-negotiated.
    #[test]
    fn a_422_10_bit_stream_gets_a_decoder_that_takes_it() {
        let frames = frames_through_decode_chain("I422_10LE").expect("decodes");
        assert_eq!(frames, 10);
    }

    /// An ordinary 8-bit 4:2:0 stream still decodes, on the host's best
    /// decoder for it.
    #[test]
    fn an_8_bit_420_stream_decodes() {
        let frames = frames_through_decode_chain("I420").expect("decodes");
        assert_eq!(frames, 10);
    }

    /// A test element that fails to open (NULL -> READY) with an error
    /// message, as a hardware decoder does without its device.
    mod fail_open {
        use gst::glib;
        use gst::prelude::*;
        use gst::subclass::prelude::*;
        use gstreamer as gst;

        glib::wrapper! {
            pub struct FailOpen(ObjectSubclass<imp::FailOpen>)
                @extends gst::Element, gst::Object;
        }

        pub fn factory() -> gst::ElementFactory {
            gst::init().unwrap();
            if gst::ElementFactory::find("stromtestfailopen").is_none() {
                gst::Element::register(
                    None,
                    "stromtestfailopen",
                    gst::Rank::NONE,
                    FailOpen::static_type(),
                )
                .unwrap();
            }
            gst::ElementFactory::find("stromtestfailopen").unwrap()
        }

        mod imp {
            use super::*;
            use std::sync::LazyLock;

            #[derive(Default)]
            pub struct FailOpen;

            #[glib::object_subclass]
            impl ObjectSubclass for FailOpen {
                const NAME: &'static str = "StromTestFailOpen";
                type Type = super::FailOpen;
                type ParentType = gst::Element;
            }
            impl ObjectImpl for FailOpen {}
            impl GstObjectImpl for FailOpen {}
            impl ElementImpl for FailOpen {
                fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
                    static META: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
                        gst::subclass::ElementMetadata::new(
                            "Fail open",
                            "Codec/Decoder/Video",
                            "Fails to open its device (test)",
                            "Strom",
                        )
                    });
                    Some(&META)
                }
                fn change_state(
                    &self,
                    transition: gst::StateChange,
                ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
                    if transition == gst::StateChange::NullToReady {
                        gst::element_imp_error!(self, gst::ResourceError::OpenRead, ["no device"]);
                        return Err(gst::StateChangeError);
                    }
                    self.parent_change_state(transition)
                }
            }
        }
    }

    /// A candidate that cannot open is skipped without touching the running
    /// pipeline: no ERROR on its bus, its state stays settled.
    #[test]
    fn a_candidate_that_cannot_open_leaves_the_pipeline_alone() {
        let failing = fail_open::factory();
        let pipeline = gst::parse::launch("fakesrc is-live=true ! fakesink")
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let (res, state, _) = pipeline.state(gst::ClockTime::from_seconds(5));
        assert!(
            res.is_ok() && state == gst::State::Playing,
            "{res:?} {state:?}"
        );
        let bin = pipeline.clone().upcast::<gst::Bin>();

        assert!(start_decoder(&bin, &failing, "dec").is_none());
        assert!(pipeline.by_name("dec").is_none());

        let identity = gst::ElementFactory::find("identity").unwrap();
        let started = start_decoder(&bin, &identity, "dec").expect("identity starts");
        assert_eq!(started.current_state(), gst::State::Playing);

        let error = pipeline
            .bus()
            .unwrap()
            .pop_filtered(&[gst::MessageType::Error]);
        let (res, _, _) = pipeline.state(gst::ClockTime::ZERO);
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(error.is_none(), "error on the bus: {error:?}");
        assert!(res.is_ok(), "pipeline state: {res:?}");
    }
}
